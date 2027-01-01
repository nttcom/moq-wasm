#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
mod decryption_error;
#[cfg(target_arch = "wasm32")]
mod e2ee;
#[cfg(target_arch = "wasm32")]
mod log_sink;
#[cfg(target_arch = "wasm32")]
mod media_broadcast;
mod mp4;
#[cfg(target_arch = "wasm32")]
mod mp4_broadcast;
mod msf_catalog;
#[cfg(any(target_arch = "wasm32", test))]
#[cfg_attr(test, allow(dead_code))]
mod request_error_code;
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
mod retention;
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
mod scope_tokens;
#[cfg(target_arch = "wasm32")]
mod session;

use wasm_bindgen::prelude::*;

/// MOQT_IMPLEMENTATION of a browser session: the released package version.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(crate) const IMPLEMENTATION: &str = concat!("moq-wasm-js/", env!("MOQ_WASM_JS_VERSION"));

#[wasm_bindgen(start)]
fn main() {
    #[cfg(feature = "console_error_panic_hook")]
    console_error_panic_hook::set_once();
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(crate) fn js_error(message: impl Into<String>) -> JsValue {
    js_sys::Error::new(&message.into()).into()
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(crate) fn anyhow_error(error: anyhow::Error) -> JsValue {
    js_error(format!("{error:#}"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_implementation_names_the_released_package_version() {
        // Arrange
        let manifest = include_str!("../package.json");

        // Act
        let version = crate::IMPLEMENTATION.strip_prefix("moq-wasm-js/").unwrap();

        // Assert
        assert!(manifest.contains(&format!("\n  \"version\": \"{version}\",\n")));
    }
}
