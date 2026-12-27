//! Legacy descriptor reads backed by the common committed public replay.
//! Recording capture uses the same replay, but freezes bounded public bodies into `capture::SessionCapture`.

pub use crate::committed_replay::{
    PublicMaterialContent, PublicMaterialDescriptor, PublicMaterialError, PublicMaterialIdentity,
    PublicMaterialLimits, PublicMaterialOrigin, PublicMaterialUse, PublicRunBoundary,
    PublicRunOutcome, RecordingSource, RunTerminalCursor, RunTerminalFact, RunTerminalPage,
    SessionPublicMaterialReader, recording_end_guarded, scan_worker_run_terminals_guarded,
};
