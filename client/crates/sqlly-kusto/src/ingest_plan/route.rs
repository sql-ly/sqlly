//! How the data travels. Small data goes inside a command, a moderate amount
//! straight to the engine when the table takes streaming, and the rest
//! through the ingestion service's queue.
//!
//! <https://learn.microsoft.com/kusto/management/data-ingestion/ingest-inline>,
//! <https://learn.microsoft.com/azure/data-explorer/ingest-data-streaming>,
//! <https://learn.microsoft.com/kusto/api/netfx/kusto-ingest-client-rest>.

/// The service documents no limit for inline data, only that it is for
/// trying things out. This is SQLLY's own line.
pub const INLINE_BYTES: u64 = 256 * 1024;
/// The service's limit for one streaming request is 4 MB, which also counts
/// what update policies produce from it; this leaves them room.
pub const STREAM_REQUEST_BYTES: usize = 2 * 1000 * 1000;
/// The hard limit for one record in a streaming request.
pub const STREAM_RECORD_BYTES: usize = 4 * 1000 * 1000;
/// Past this, streaming is many requests where the queue takes one file.
pub const STREAM_TOTAL_BYTES: u64 = 40 * 1000 * 1000;
/// One queued file. The service advises 100 MB to 1 GB before compression.
pub const QUEUED_FILE_BYTES: usize = 100 * 1000 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Route {
    /// `.ingest inline`: one command, all or nothing, readable at once.
    Inline,
    /// Requests to the engine; each is all or nothing.
    Streaming,
    /// Files handed to the ingestion service, loaded within the batching
    /// time.
    Queued,
}

/// Why a route is not open for this load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Closed {
    /// More data than one command should carry.
    TooLargeForInline,
    /// SQLLY's own editing of query text would change this data.
    NotCommandSafe,
    /// Parquet and Avro files are not text.
    BinaryFile,
    /// A streaming request takes no Parquet, and Avro only with a mapping
    /// stored on the table.
    FormatNotStreamed,
    /// The table's streaming policy is off or could not be read.
    StreamingOff,
    /// One record is larger than a request may be.
    RecordTooLargeToStream,
    /// The connection goes through a relay, which carries queries only.
    NeedsDirectConnection,
    /// A local emulator has no ingestion service.
    NoIngestionService,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RouteInput {
    pub bytes: u64,
    pub largest_record: usize,
    pub binary: bool,
    /// `None` when the policy could not be read.
    pub streaming_enabled: Option<bool>,
    /// The table is made by this load. The streaming service may take five
    /// minutes to see it.
    pub new_table: bool,
    pub direct: bool,
    pub local_emulator: bool,
    /// False when the command text would be altered before it is sent.
    pub command_safe: bool,
}

impl RouteInput {
    /// Why `route` cannot be used, or `None` when it can.
    pub fn closed(&self, route: Route) -> Option<Closed> {
        match route {
            Route::Inline if self.binary => Some(Closed::BinaryFile),
            Route::Inline if self.bytes > INLINE_BYTES => Some(Closed::TooLargeForInline),
            Route::Inline if !self.command_safe => Some(Closed::NotCommandSafe),
            Route::Inline => None,
            _ if !self.direct => Some(Closed::NeedsDirectConnection),
            Route::Streaming if self.binary => Some(Closed::FormatNotStreamed),
            Route::Streaming if self.largest_record > STREAM_RECORD_BYTES => {
                Some(Closed::RecordTooLargeToStream)
            }
            Route::Streaming if self.streaming_enabled != Some(true) => Some(Closed::StreamingOff),
            Route::Streaming => None,
            Route::Queued if self.local_emulator => Some(Closed::NoIngestionService),
            Route::Queued => None,
        }
    }

    /// The route to offer first, or `None` when none is open.
    pub fn best(&self) -> Option<Route> {
        let open = |route| self.closed(route).is_none();
        if open(Route::Inline) {
            Some(Route::Inline)
        } else if open(Route::Streaming) && !self.new_table && self.bytes <= STREAM_TOTAL_BYTES {
            Some(Route::Streaming)
        } else if open(Route::Queued) {
            Some(Route::Queued)
        } else if open(Route::Streaming) {
            Some(Route::Streaming)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(bytes: u64) -> RouteInput {
        RouteInput {
            bytes,
            streaming_enabled: Some(true),
            direct: true,
            command_safe: true,
            ..RouteInput::default()
        }
    }

    #[test]
    fn size_decides_first() {
        assert_eq!(input(1).best(), Some(Route::Inline));
        assert_eq!(input(INLINE_BYTES + 1).best(), Some(Route::Streaming));
        assert_eq!(input(STREAM_TOTAL_BYTES + 1).best(), Some(Route::Queued));
    }

    #[test]
    fn a_closed_route_is_never_chosen() {
        let mut big = input(INLINE_BYTES + 1);
        big.streaming_enabled = None;
        assert_eq!(big.best(), Some(Route::Queued));
        big.direct = false;
        assert_eq!(big.best(), None);
        assert_eq!(
            big.closed(Route::Queued),
            Some(Closed::NeedsDirectConnection)
        );
        let mut unsafe_text = input(10);
        unsafe_text.command_safe = false;
        assert_eq!(unsafe_text.best(), Some(Route::Streaming));
        let mut parquet = input(10);
        parquet.binary = true;
        assert_eq!(parquet.best(), Some(Route::Queued));
        parquet.local_emulator = true;
        assert_eq!(parquet.best(), None);
        let mut wide = input(INLINE_BYTES + 1);
        wide.largest_record = STREAM_RECORD_BYTES + 1;
        assert_eq!(wide.best(), Some(Route::Queued));
        let mut fresh = input(INLINE_BYTES + 1);
        fresh.new_table = true;
        assert_eq!(fresh.best(), Some(Route::Queued));
    }
}
