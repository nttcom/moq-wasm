mod encoded;
#[cfg(feature = "htj2k")]
mod htj2k;

use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI32, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::Result;
use broadcast::{Broadcast, RelayConnection, TokenRefreshTask};
use tokio::{runtime::Runtime, task::JoinHandle, time::timeout};

use crate::{
    libobs::{
        OBS_OUTPUT_CONNECT_FAILED, ObsData, ObsOutput, ObsOutputInfo, obs_data_get_bool,
        obs_data_get_string, obs_data_release, obs_output_begin_data_capture,
        obs_output_end_data_capture, obs_output_set_last_error, obs_output_signal_stop,
        obs_register_output_s,
    },
    publish_settings::{PublishSettings, read_token_file},
};

pub(crate) use encoded::PROTOCOL;

/// Stopping waits this long for the relay to take the session close, so a
/// relay that went away cannot hold up OBS.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) fn register() {
    encoded::register();
    #[cfg(feature = "htj2k")]
    htj2k::register();
}

/// What one kind of output does with the relay session and the media OBS
/// delivers; `MoqtOutput` runs the stream lifecycle around it.
trait Publish: Sized + Send + 'static {
    const NAME: &'static CStr;

    /// A new reference to the settings that name the destination.
    ///
    /// # Safety
    /// `output` is a live output of this kind.
    unsafe fn settings(output: *mut ObsOutput) -> *mut ObsData;

    /// Readies libobs to deliver the media once the data capture begins.
    ///
    /// # Safety
    /// `output` is a live output of this kind.
    unsafe fn prepare(output: *mut ObsOutput) -> bool;

    /// The state of a session that announced `broadcast`, made on the
    /// output's runtime.
    fn open(broadcast: Broadcast, output: &Arc<Shared<Self>>) -> Result<Self>;

    fn broadcast(&self) -> &Broadcast;
}

/// The callbacks every output kind shares; each kind adds the ones that take
/// its media.
fn output_info<P: Publish>(id: &'static CStr) -> ObsOutputInfo {
    ObsOutputInfo {
        id: id.as_ptr(),
        flags: 0,
        get_name: Some(get_name::<P>),
        create: Some(create::<P>),
        destroy: Some(destroy::<P>),
        start: Some(start::<P>),
        stop: Some(stop::<P>),
        raw_video: None,
        raw_audio: None,
        encoded_packet: None,
        update: None,
        get_defaults: None,
        get_properties: None,
        unused1: None,
        get_total_bytes: Some(get_total_bytes::<P>),
        get_dropped_frames: Some(get_dropped_frames::<P>),
        type_data: ptr::null_mut(),
        free_type_data: None,
        get_congestion: None,
        get_connect_time_ms: None,
        encoded_video_codecs: ptr::null(),
        encoded_audio_codecs: ptr::null(),
        raw_audio2: None,
        protocols: ptr::null(),
    }
}

fn register_output(info: &ObsOutputInfo) {
    // SAFETY: libobs copies `info`, and every string in it is static.
    unsafe { obs_register_output_s(info, size_of::<ObsOutputInfo>()) };
}

#[derive(Clone, Copy)]
struct OutputHandle(*mut ObsOutput);

// SAFETY: libobs lets any thread call the output functions used here, as its
// own outputs do from their connect and send threads, and the output outlives
// the `MoqtOutput` that holds the handle.
unsafe impl Send for OutputHandle {}
unsafe impl Sync for OutputHandle {}

struct Publishing<P> {
    media: P,
    /// Re-reads the token file while the session is up.
    _token_refresh: Option<TokenRefreshTask>,
}

struct Shared<P> {
    output: OutputHandle,
    /// Set while the relay session is up. Never held across a libobs call
    /// that can wait for the threads that deliver the media.
    publishing: Mutex<Option<Publishing<P>>>,
    total_bytes: AtomicU64,
    dropped_frames: AtomicI32,
}

struct MoqtOutput<P> {
    shared: Arc<Shared<P>>,
    runtime: Runtime,
    connect_task: Mutex<Option<JoinHandle<()>>>,
}

impl<P: Publish> MoqtOutput<P> {
    fn start(&self) -> bool {
        let settings = match self.read_settings() {
            Ok(settings) => settings,
            Err(error) => {
                self.shared.set_last_error(&format!("{error:#}"));
                return false;
            }
        };
        // SAFETY: `output` is the live output this instance was created for.
        if !unsafe { P::prepare(self.shared.output.0) } {
            return false;
        }
        self.shared.total_bytes.store(0, Ordering::Relaxed);
        self.shared.dropped_frames.store(0, Ordering::Relaxed);
        let task = self.runtime.spawn(self.shared.clone().connect(settings));
        *self.connect_task.lock().expect("connect task lock") = Some(task);
        true
    }

    /// The destination's settings, with the token read from the token file
    /// when one is set.
    fn read_settings(&self) -> Result<PublishSettings> {
        let settings = self.shared.read_settings()?;
        let Some(path) = &settings.token_file else {
            return Ok(settings);
        };
        let token = self.runtime.block_on(read_token_file(path))?;
        settings.with_token(token)
    }

    fn stop(&self) {
        let publishing = self.cancel();
        // SAFETY: `output` is the live output this instance was created for.
        unsafe { obs_output_end_data_capture(self.shared.output.0) };
        self.close(publishing);
    }

    /// Ends the connect task and takes the session it may have opened. The
    /// task has no await point between storing the session and starting the
    /// data capture, so once it is joined it has done both or neither.
    fn cancel(&self) -> Option<Publishing<P>> {
        if let Some(task) = self.connect_task.lock().expect("connect task lock").take() {
            task.abort();
            let _ = self.runtime.block_on(task);
        }
        self.shared.take_publishing()
    }

    fn close(&self, publishing: Option<Publishing<P>>) {
        let Some(publishing) = publishing else {
            return;
        };
        let broadcast = publishing.media.broadcast();
        // The timer needs the runtime, so it is made inside `block_on`.
        self.runtime.block_on(async {
            let _ = timeout(CLOSE_TIMEOUT, broadcast.connection().close()).await;
        });
        let track_namespace = broadcast.namespace().join("/");
        tracing::info!(%track_namespace, "OBS output stopped");
    }
}

impl<P: Publish> Shared<P> {
    fn read_settings(&self) -> Result<PublishSettings> {
        // SAFETY: the settings are a live reference that is given back, and
        // the strings are copied before that.
        unsafe {
            let settings = P::settings(self.output.0);
            let result = PublishSettings::new(
                &string_setting(settings, c"server"),
                &string_setting(settings, c"namespace"),
                &string_setting(settings, c"bearer_token"),
                &string_setting(settings, c"bearer_token_file"),
                obs_data_get_bool(settings, c"insecure_skip_tls_verify".as_ptr()),
            );
            obs_data_release(settings);
            result
        }
    }

    async fn connect(self: Arc<Self>, settings: PublishSettings) {
        let url = settings.target.url.clone();
        let track_namespace = settings.namespace.join("/");
        let publishing = match self.open(settings).await {
            Ok(publishing) => publishing,
            Err(error) => {
                let error = format!("{error:#}");
                tracing::error!(%error, %url, %track_namespace, "OBS output failed to connect");
                self.signal_stop(OBS_OUTPUT_CONNECT_FAILED, &error);
                return;
            }
        };
        tracing::info!(%url, %track_namespace, "OBS output connected");
        *self.publishing.lock().expect("publishing lock") = Some(publishing);
        // SAFETY: `output` is live until `destroy`, which joins this task first.
        if !unsafe { obs_output_begin_data_capture(self.output.0, 0) } {
            self.take_publishing();
        }
    }

    async fn open(self: &Arc<Self>, settings: PublishSettings) -> Result<Publishing<P>> {
        let connection = RelayConnection::new(Some(settings.target));
        let broadcast = Broadcast::new(connection.clone(), settings.namespace);
        broadcast.announce().await?;
        let token_refresh = settings.token_file.map(|path| {
            TokenRefreshTask::run(connection, move |_| {
                let path = path.clone();
                async move { read_token_file(&path).await }
            })
        });
        Ok(Publishing {
            media: P::open(broadcast, self)?,
            _token_refresh: token_refresh,
        })
    }

    fn take_publishing(&self) -> Option<Publishing<P>> {
        self.publishing.lock().expect("publishing lock").take()
    }

    /// Runs `deliver` on the session's media state, if the session is up,
    /// and ends the session with `code` when it fails.
    fn deliver(&self, code: c_int, deliver: impl FnOnce(&mut P) -> Result<()>) {
        let mut publishing = self.publishing.lock().expect("publishing lock");
        let Some(state) = publishing.as_mut() else {
            return;
        };
        if let Err(error) = deliver(&mut state.media) {
            let track_namespace = state.media.broadcast().namespace().join("/");
            *publishing = None;
            drop(publishing);
            self.fail(code, &track_namespace, &error);
        }
    }

    fn fail(&self, code: c_int, track_namespace: &str, error: &anyhow::Error) {
        let error = format!("{error:#}");
        tracing::error!(%error, %track_namespace, "OBS output stopped on an error");
        self.signal_stop(code, &error);
    }

    fn set_last_error(&self, message: &str) {
        let message = CString::new(message.replace('\0', " ")).unwrap_or_default();
        // SAFETY: `output` is live and libobs copies the message.
        unsafe { obs_output_set_last_error(self.output.0, message.as_ptr()) };
    }

    fn signal_stop(&self, code: c_int, message: &str) {
        self.set_last_error(message);
        // SAFETY: `output` is live; libobs ends the capture on its own thread.
        unsafe { obs_output_signal_stop(self.output.0, code) };
    }
}

/// # Safety
/// `settings` is a live `obs_data_t`.
unsafe fn string_setting(settings: *mut ObsData, name: &CStr) -> String {
    // SAFETY: the caller's contract; libobs returns a NUL-terminated string
    // (empty when the setting is unset) that is copied here.
    unsafe {
        let value = obs_data_get_string(settings, name.as_ptr());
        if value.is_null() {
            return String::new();
        }
        CStr::from_ptr(value).to_string_lossy().trim().to_owned()
    }
}

/// A panic that left a callback would abort OBS, along with any recording it
/// is making, so it ends here and the callback reports `fallback`.
fn contain_panic<T>(fallback: T, callback: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(callback)).unwrap_or_else(|_| {
        tracing::error!("OBS output callback panicked");
        fallback
    })
}

unsafe extern "C" fn get_name<P: Publish>(_type_data: *mut c_void) -> *const c_char {
    P::NAME.as_ptr()
}

unsafe extern "C" fn create<P: Publish>(
    _settings: *mut ObsData,
    output: *mut ObsOutput,
) -> *mut c_void {
    let Ok(runtime) = Runtime::new() else {
        return ptr::null_mut();
    };
    Box::into_raw(Box::new(MoqtOutput::<P> {
        shared: Arc::new(Shared {
            output: OutputHandle(output),
            publishing: Mutex::new(None),
            total_bytes: AtomicU64::new(0),
            dropped_frames: AtomicI32::new(0),
        }),
        runtime,
        connect_task: Mutex::new(None),
    }))
    .cast()
}

// SAFETY (all callbacks below and the media callbacks of each kind): libobs
// passes the pointer `create` returned, and calls `destroy` once, after every
// other callback has returned.

/// # Safety
/// `data` is the pointer `create::<P>` returned, not yet destroyed.
unsafe fn output<'a, P>(data: *mut c_void) -> &'a MoqtOutput<P> {
    unsafe { &*data.cast::<MoqtOutput<P>>() }
}

unsafe extern "C" fn destroy<P: Publish>(data: *mut c_void) {
    let output = unsafe { Box::from_raw(data.cast::<MoqtOutput<P>>()) };
    contain_panic((), || {
        let publishing = output.cancel();
        output.close(publishing);
    });
}

unsafe extern "C" fn start<P: Publish>(data: *mut c_void) -> bool {
    let output = unsafe { output::<P>(data) };
    contain_panic(false, || output.start())
}

unsafe extern "C" fn stop<P: Publish>(data: *mut c_void, _ts: u64) {
    let output = unsafe { output::<P>(data) };
    contain_panic((), || output.stop());
}

unsafe extern "C" fn get_total_bytes<P: Publish>(data: *mut c_void) -> u64 {
    let output = unsafe { output::<P>(data) };
    output.shared.total_bytes.load(Ordering::Relaxed)
}

unsafe extern "C" fn get_dropped_frames<P: Publish>(data: *mut c_void) -> c_int {
    let output = unsafe { output::<P>(data) };
    output.shared.dropped_frames.load(Ordering::Relaxed)
}
