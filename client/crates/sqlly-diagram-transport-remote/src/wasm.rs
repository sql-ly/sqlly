//! Browser WebSocket & Fetch gRPC-Web adapters (wasm32 + `wasm-ws` feature,
//! Spec §§6.1–6.3).
//!
//! Single-threaded (`!Send` futures on `wasm32-unknown-unknown`); never holds
//! borrows across `.await`; shares [`crate::framing`] and [`crate::grpc_web`]
//! with native targets.

use std::cell::RefCell;
use std::rc::Rc;

use futures::StreamExt;
use futures::channel::{mpsc, oneshot};
use prost::Message as _;
use sqlly_diagram_protocol::version::SUBPROTOCOL;
use sqlly_diagram_protocol::wire;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    BinaryType, CloseEvent, ErrorEvent, Headers, MessageEvent, Request, RequestInit, RequestMode,
    Response, WebSocket,
};

use crate::grpc_web::{
    self, GRPC_WEB_CONTENT_TYPE, GrpcStatus, UnaryMethod, decode_get_changes, decode_get_snapshot,
    decode_open_room, decode_submit, encode_get_changes, encode_get_snapshot, encode_open_room,
    encode_submit,
};
use crate::{
    DiagramTransport, EventStream, OpenRoom, SessionInfo, TransportError, TransportFuture,
};

const INBOUND_CHANNEL_BOUND: usize = 256;

/// Closure handles kept alive for the lifetime of an open browser `WebSocket`.
struct ActiveSocket {
    ws: WebSocket,
    _onopen: Closure<dyn FnMut(JsValue)>,
    _onmessage: Closure<dyn FnMut(MessageEvent)>,
    _onerror: Closure<dyn FnMut(ErrorEvent)>,
    _onclose: Closure<dyn FnMut(CloseEvent)>,
}

impl Drop for ActiveSocket {
    fn drop(&mut self) {
        self.ws.set_onopen(None);
        self.ws.set_onmessage(None);
        self.ws.set_onerror(None);
        self.ws.set_onclose(None);
        let _ = self.ws.close();
    }
}

#[derive(Default)]
struct BrowserWsInner {
    socket: Option<ActiveSocket>,
    rx: Option<mpsc::Receiver<Result<Vec<u8>, TransportError>>>,
}

/// Browser `WebSocket` implementation of [`DiagramTransport`] (Spec §6.3).
#[derive(Clone, Default)]
pub struct BrowserWsTransport {
    inner: Rc<RefCell<BrowserWsInner>>,
}

impl BrowserWsTransport {
    /// Create a disconnected browser WebSocket transport.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl DiagramTransport for BrowserWsTransport {
    fn connect(&self, request: OpenRoom) -> TransportFuture<'_, SessionInfo> {
        let inner = Rc::clone(&self.inner);
        Box::pin(async move {
            // Drop any previous socket before dialing.
            {
                let mut guard = inner.borrow_mut();
                guard.socket = None;
                guard.rx = None;
            }

            let ws = WebSocket::new_with_str(&request.url, SUBPROTOCOL)
                .map_err(|err| TransportError::Connect(js_err_string(err)))?;
            ws.set_binary_type(BinaryType::Arraybuffer);

            let (tx, mut rx) =
                mpsc::channel::<Result<Vec<u8>, TransportError>>(INBOUND_CHANNEL_BOUND);
            let (open_tx, open_rx) = oneshot::channel::<Result<(), TransportError>>();
            let open_tx = Rc::new(RefCell::new(Some(open_tx)));

            let open_tx_ok = Rc::clone(&open_tx);
            let onopen = Closure::<dyn FnMut(JsValue)>::new(move |_ev: JsValue| {
                if let Some(tx) = open_tx_ok.borrow_mut().take() {
                    let _ = tx.send(Ok(()));
                }
            });

            let mut msg_tx = tx.clone();
            let onmessage = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
                let data = ev.data();
                let item = if let Ok(buf) = data.clone().dyn_into::<js_sys::ArrayBuffer>() {
                    Ok(js_sys::Uint8Array::new(&buf).to_vec())
                } else if data.is_string() {
                    // Spec §6.3: reject text frames explicitly.
                    Err(TransportError::TextFrame)
                } else {
                    Err(TransportError::Decode(
                        "unexpected non-ArrayBuffer WebSocket message".to_owned(),
                    ))
                };
                let _ = msg_tx.try_send(item);
            });

            let open_tx_err = Rc::clone(&open_tx);
            let mut err_tx = tx.clone();
            let onerror = Closure::<dyn FnMut(ErrorEvent)>::new(move |ev: ErrorEvent| {
                let msg = ev.message();
                let err = TransportError::Connect(if msg.is_empty() {
                    "browser WebSocket error".to_owned()
                } else {
                    msg
                });
                if let Some(tx) = open_tx_err.borrow_mut().take() {
                    let _ = tx.send(Err(err));
                } else {
                    let _ = err_tx.try_send(Err(err));
                }
            });

            let open_tx_close = Rc::clone(&open_tx);
            let mut close_tx = tx;
            let onclose = Closure::<dyn FnMut(CloseEvent)>::new(move |_ev: CloseEvent| {
                if let Some(tx) = open_tx_close.borrow_mut().take() {
                    let _ = tx.send(Err(TransportError::Closed));
                }
                let _ = close_tx.try_send(Err(TransportError::Closed));
            });

            ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));
            ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
            ws.set_onerror(Some(onerror.as_ref().unchecked_ref()));
            ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));

            // Hold socket closures alive during handshake without borrowing across await.
            let active = ActiveSocket {
                ws: ws.clone(),
                _onopen: onopen,
                _onmessage: onmessage,
                _onerror: onerror,
                _onclose: onclose,
            };
            inner.borrow_mut().socket = Some(active);

            open_rx.await.map_err(|_| TransportError::Closed)??;

            let selected = ws.protocol();
            crate::endpoint::check_subprotocol(
                (!selected.is_empty()).then_some(selected.as_str()),
            )?;

            // Send initial OpenRoomRequest binary frame.
            let req_bytes = request.request.encode_to_vec();
            ws.send_with_u8_array(&req_bytes)
                .map_err(|err| TransportError::Send(js_err_string(err)))?;

            // Receive OpenRoomResponse frame.
            let open_bytes = rx.next().await.ok_or(TransportError::Closed)??;
            let response =
                wire::OpenRoomResponse::decode(open_bytes.as_slice()).map_err(|err| {
                    TransportError::Handshake(format!(
                        "first frame is not an OpenRoomResponse: {err}"
                    ))
                })?;

            // Receive optional SnapshotResponse frame.
            let snapshot = if response.snapshot_required {
                let snap_bytes = rx.next().await.ok_or(TransportError::Closed)??;
                Some(
                    wire::SnapshotResponse::decode(snap_bytes.as_slice()).map_err(|err| {
                        TransportError::Handshake(format!("expected a snapshot frame: {err}"))
                    })?,
                )
            } else {
                None
            };

            inner.borrow_mut().rx = Some(rx);
            Ok(SessionInfo { response, snapshot })
        })
    }

    fn send(&self, message: wire::ClientEnvelope) -> TransportFuture<'_, ()> {
        let inner = Rc::clone(&self.inner);
        Box::pin(async move {
            let frame = crate::framing::encode_client_frame(&message)?;
            let ws = inner
                .borrow()
                .socket
                .as_ref()
                .map(|active| active.ws.clone())
                .ok_or(TransportError::Closed)?;
            ws.send_with_u8_array(&frame)
                .map_err(|err| TransportError::Send(js_err_string(err)))
        })
    }

    fn events(&self) -> EventStream {
        let rx = self.inner.borrow_mut().rx.take();
        Box::pin(futures::stream::unfold(rx, |mut maybe_rx| async move {
            let rx = maybe_rx.as_mut()?;
            match rx.next().await {
                Some(Ok(bytes)) => {
                    let decoded = crate::framing::decode_server_frame(&bytes);
                    let fatal = decoded.is_err();
                    Some((decoded, if fatal { None } else { maybe_rx }))
                }
                Some(Err(err)) => Some((Err(err), None)),
                None => None,
            }
        }))
    }

    fn close(&self) -> TransportFuture<'_, ()> {
        let inner = Rc::clone(&self.inner);
        Box::pin(async move {
            let mut guard = inner.borrow_mut();
            guard.socket = None;
            guard.rx = None;
            Ok(())
        })
    }
}

/// Browser Fetch client for the unary gRPC-Web `DiagramService` RPCs
/// (Spec §§6.1–6.2).
#[derive(Clone, Debug)]
pub struct BrowserGrpcWebClient {
    base_url: String,
    bearer_token: Option<String>,
}

impl BrowserGrpcWebClient {
    /// Create a gRPC-Web Fetch client targeting `base_url` (e.g. `"https://sqlly.app"`).
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            bearer_token: None,
        }
    }

    /// Attach a short-lived bearer token sent in the `Authorization` header.
    #[must_use]
    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }

    /// Invoke `DiagramService/OpenRoom`.
    pub async fn open_room(
        &self,
        request: &wire::OpenRoomRequest,
    ) -> Result<(wire::OpenRoomResponse, GrpcStatus), TransportError> {
        let body = encode_open_room(request)?;
        let (resp_bytes, hdr_status, hdr_msg) = self.post(UnaryMethod::OpenRoom, &body).await?;
        decode_open_room(&resp_bytes, hdr_status, hdr_msg.as_deref())
    }

    /// Invoke `DiagramService/GetSnapshot`.
    pub async fn get_snapshot(
        &self,
        request: &wire::SnapshotRequest,
    ) -> Result<(wire::SnapshotResponse, GrpcStatus), TransportError> {
        let body = encode_get_snapshot(request)?;
        let (resp_bytes, hdr_status, hdr_msg) = self.post(UnaryMethod::GetSnapshot, &body).await?;
        decode_get_snapshot(&resp_bytes, hdr_status, hdr_msg.as_deref())
    }

    /// Invoke `DiagramService/Submit`.
    pub async fn submit(
        &self,
        batch: &wire::CommandBatch,
    ) -> Result<(wire::CommandResult, GrpcStatus), TransportError> {
        let body = encode_submit(batch)?;
        let (resp_bytes, hdr_status, hdr_msg) = self.post(UnaryMethod::Submit, &body).await?;
        decode_submit(&resp_bytes, hdr_status, hdr_msg.as_deref())
    }

    /// Invoke `DiagramService/GetChanges`.
    pub async fn get_changes(
        &self,
        request: &wire::ChangesRequest,
    ) -> Result<(wire::ChangesResponse, GrpcStatus), TransportError> {
        let body = encode_get_changes(request)?;
        let (resp_bytes, hdr_status, hdr_msg) = self.post(UnaryMethod::GetChanges, &body).await?;
        decode_get_changes(&resp_bytes, hdr_status, hdr_msg.as_deref())
    }

    async fn post(
        &self,
        method: UnaryMethod,
        framed_body: &[u8],
    ) -> Result<(Vec<u8>, Option<u32>, Option<String>), TransportError> {
        let window = web_sys::window()
            .ok_or_else(|| TransportError::Connect("no browser window available".to_owned()))?;
        let headers = Headers::new().map_err(|err| TransportError::Send(js_err_string(err)))?;
        headers
            .set("Content-Type", GRPC_WEB_CONTENT_TYPE)
            .map_err(|err| TransportError::Send(js_err_string(err)))?;
        headers
            .set("Accept", GRPC_WEB_CONTENT_TYPE)
            .map_err(|err| TransportError::Send(js_err_string(err)))?;
        headers
            .set("X-Grpc-Web", "1")
            .map_err(|err| TransportError::Send(js_err_string(err)))?;
        if let Some(token) = &self.bearer_token {
            headers
                .set("Authorization", &format!("Bearer {token}"))
                .map_err(|err| TransportError::Send(js_err_string(err)))?;
        }

        let body_array = js_sys::Uint8Array::from(framed_body);
        let init = RequestInit::new();
        init.set_method("POST");
        init.set_mode(RequestMode::Cors);
        init.set_headers(&headers);
        init.set_body(&body_array.into());

        let url = method.url(&self.base_url);
        let request = Request::new_with_str_and_init(&url, &init)
            .map_err(|err| TransportError::Send(js_err_string(err)))?;

        let resp_val = JsFuture::from(window.fetch_with_request(&request))
            .await
            .map_err(|err| TransportError::Connect(js_err_string(err)))?;
        let resp: Response = resp_val
            .dyn_into()
            .map_err(|err| TransportError::Decode(js_err_string(err)))?;

        let status = resp.status();
        if !(200..300).contains(&status) {
            return Err(TransportError::Connect(format!(
                "gRPC-Web HTTP error status {status}"
            )));
        }

        let resp_headers = resp.headers();
        let hdr_status = resp_headers
            .get("grpc-status")
            .ok()
            .flatten()
            .and_then(|s| s.trim().parse::<u32>().ok());
        let hdr_message = resp_headers.get("grpc-message").ok().flatten();

        let buf_promise = resp
            .array_buffer()
            .map_err(|err| TransportError::Decode(js_err_string(err)))?;
        let buf_val = JsFuture::from(buf_promise)
            .await
            .map_err(|err| TransportError::Decode(js_err_string(err)))?;
        let buf: js_sys::ArrayBuffer = buf_val
            .dyn_into()
            .map_err(|err| TransportError::Decode(js_err_string(err)))?;
        let bytes = js_sys::Uint8Array::new(&buf).to_vec();
        let _ = grpc_web::FRAME_HEADER_LEN;
        Ok((bytes, hdr_status, hdr_message))
    }
}

fn js_err_string(value: JsValue) -> String {
    value
        .as_string()
        .or_else(|| {
            js_sys::JSON::stringify(&value)
                .ok()
                .and_then(|s| s.as_string())
        })
        .unwrap_or_else(|| format!("{value:?}"))
}
