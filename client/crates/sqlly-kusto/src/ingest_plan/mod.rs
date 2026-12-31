//! Getting data into a table: reading a local file record by record, checking
//! every value against the type it will be stored as, encoding it so it
//! arrives unchanged, choosing how it travels, and building the commands.
//!
//! The rule throughout is that a value either arrives exactly or is reported.
//! The service itself turns a value it cannot read into null, cuts a string
//! past 1 MB and replaces broken UTF-8, all while reporting success, so those
//! cases are found here, before anything is sent.

pub mod avro;
pub mod commands;
pub mod encode;
pub mod outcome;
pub mod queue;
pub mod reader;
pub mod route;
pub mod source;
pub mod survey;
pub mod values;

pub use commands::{BatchingPolicy, ColumnSpec, QueryIngest};
pub use encode::{Chunk, Encoder};
pub use outcome::{LoadReport, PieceResult, Verdict};
pub use reader::{Raw, ReadError, ReadOptions, TextFormat, for_each_record};
pub use route::{Route, RouteInput};
pub use source::StorageSource;
pub use survey::Survey;
pub use values::{Problem, ScalarType};
