use std::sync::atomic::{AtomicBool, Ordering};

use jni::{Env, EnvUnowned, errors::ThrowRuntimeExAndDefault, objects::JObject};

use crate::errors::MoqError;

static INITIALIZED: AtomicBool = AtomicBool::new(false);

pub(crate) fn require_initialized() -> Result<(), MoqError> {
    if INITIALIZED.load(Ordering::Acquire) {
        return Ok(());
    }
    Err(MoqError::invalid_argument(
        "system certificate verification on Android requires NativeInit.init(context) from \
         com.nttcom.moqwasm.internal.NativeInit before the first connection",
    ))
}

fn initialize(env: &mut Env<'_>, context: JObject<'_>) -> jni::errors::Result<()> {
    if INITIALIZED.load(Ordering::Acquire) {
        return Ok(());
    }
    rustls_platform_verifier::android::init_with_env(env, context)?;
    INITIALIZED.store(true, Ordering::Release);
    Ok(())
}

/// Called by the Kotlin SDK as `NativeInit.init(context)` before the first
/// connection with system certificate verification.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_nttcom_moqwasm_internal_NativeInit_init<'local>(
    mut env: EnvUnowned<'local>,
    _this: JObject<'local>,
    context: JObject<'local>,
) {
    env.with_env(|env| initialize(env, context))
        .resolve::<ThrowRuntimeExAndDefault>()
}
