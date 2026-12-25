#![forbid(unsafe_code)]

pub mod arrow;
mod remote;
mod transport;

pub use transport::{
    ExternalTableAttachment, LanceClient, LanceTransport, cancel_handle, execute_on_client,
    execute_on_client_with_external_tables, open_client, open_client_cancellable,
};
