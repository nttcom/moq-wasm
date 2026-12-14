use std::fmt::Debug;

#[cfg(target_arch = "wasm32")]
use crate::modules::transport::browser::browser_connection_creator::BrowserConnectionCreator;
use crate::modules::transport::transport_connection_creator::TransportConnectionCreator;
#[cfg(not(target_arch = "wasm32"))]
use crate::modules::transport::{
    native::native_connection_creator::NativeConnectionCreator,
    quic::quic_connection_creator::QUICConnectionCreator,
};

#[expect(
    private_bounds,
    reason = "the connection creators stay crate-private on purpose"
)]
pub trait TransportProtocol: 'static + Debug {
    type ConnectionCreator: TransportConnectionCreator;
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(non_camel_case_types)]
#[derive(Debug)]
pub struct QUIC;

#[cfg(not(target_arch = "wasm32"))]
impl TransportProtocol for QUIC {
    type ConnectionCreator = QUICConnectionCreator;
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(non_camel_case_types)]
#[derive(Debug)]
pub struct NATIVE;

#[cfg(not(target_arch = "wasm32"))]
impl TransportProtocol for NATIVE {
    type ConnectionCreator = NativeConnectionCreator;
}

#[cfg(target_arch = "wasm32")]
#[allow(non_camel_case_types)]
#[derive(Debug)]
pub struct BROWSER;

#[cfg(target_arch = "wasm32")]
impl TransportProtocol for BROWSER {
    type ConnectionCreator = BrowserConnectionCreator;
}
