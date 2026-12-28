//! Agent Service Module
//!
//! Provides high-level agent functionality for managing conversations,
//! executing tools, and coordinating with LLM providers.

pub mod compaction_boundary;
pub mod context;
pub mod error;
pub mod service;
pub mod stamp_repair;

// Re-exports
pub use context::AgentContext;
pub use error::{AgentError, Result, format_user_error};
pub use service::{
    AgentResponse, AgentService, AgentStreamResponse, ApprovalCallback, BgTaskMeta, BrainRebuild,
    ChannelSessionEvent, MessageQueueCallback, PendingOrigin, ProgressCallback, ProgressEvent,
    PushOrigin, QueuedUserMessage, SshPasswordCallback, SudoCallback, ToolApprovalInfo,
};
