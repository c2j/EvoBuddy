//! Plugin RPC and the streaming event bus — host-internal contracts.
//!
//! These traits are the seam between an in-process plugin and the host's
//! command/event plumbing. **External (out-of-process) plugins never see
//! them**: their only contracts are `plugin.json` and the stdio NDJSON
//! protocol. `eb-api`'s version is the host version, so letting external
//! plugins depend on it would re-couple the two release cycles this design
//! exists to separate.

use std::sync::Arc;

use rutis::{CordisError, Ctx, TypeKey};
use serde_json::Value;

/// What the host knows about the plugin an RPC is addressed to.
#[derive(Clone, Debug)]
pub struct PluginRuntimeCtx {
    pub plugin_id: String,
    /// Per-plugin writable directory (`~/.evobuddy/plugins/<id>/data` or the
    /// host's data dir equivalent).
    pub data_dir: std::path::PathBuf,
    pub host_version: String,
}

/// A plugin handler's failure, mapped onto JSON-RPC error codes by the
/// transport that carries it.
#[derive(Clone, Debug)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(-32603, message)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for RpcError {}

/// Answers `invoke` calls aimed at one plugin. `method` is the command name
/// the frontend sent (e.g. `run.startScenario`); `params` is its JSON args.
/// Implementations must return promptly — long work belongs on a worker
/// thread that reports through [`EventEmitter`].
pub trait PluginRpcHandler: Send + Sync + 'static {
    fn invoke(
        &self,
        method: &str,
        params: Value,
        ctx: &PluginRuntimeCtx,
    ) -> Result<Value, RpcError>;
}

/// The host-provided push channel. The host routes `emit` to the plugin's web
/// surface (SSE today); plugins never open sockets themselves.
pub trait EventEmitter: Send + Sync {
    fn emit(&self, plugin_id: &str, topic: &str, payload: Value);
}

/// Per-plugin service key: same trait type, qualified by plugin id so two
/// plugins cannot shadow each other.
fn rpc_key(plugin_id: &str) -> TypeKey {
    TypeKey::keyed_dynamic::<dyn PluginRpcHandler>(plugin_id)
}

/// Provide an RPC handler under `plugin_id`. The returned disposer removes
/// the service when the plugin's fiber unloads.
pub fn provide_rpc(
    ctx: &Ctx,
    plugin_id: &str,
    handler: Arc<dyn PluginRpcHandler>,
) -> Result<rutis::Disposer, CordisError> {
    ctx.provide_as::<dyn PluginRpcHandler>(rpc_key(plugin_id), handler)
}

/// Fetch the RPC handler a plugin provided, if any.
pub fn rpc_handler(ctx: &Ctx, plugin_id: &str) -> Option<Arc<dyn PluginRpcHandler>> {
    ctx.get_as::<dyn PluginRpcHandler>(rpc_key(plugin_id))
}
