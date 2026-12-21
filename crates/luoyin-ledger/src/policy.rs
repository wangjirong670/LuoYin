use std::sync::Arc;

use crate::main_gate::{ConfirmMergeRequest, FileDiffEntry};
use crate::verify::VerifyReport;

/// Read-only context passed to LSM-style `GatePolicy` hooks right before committing a merge.
///
/// A `GatePolicy` is ONLY invoked after every kernel physical invariant has already succeeded
/// (CAS head checks, `Corrects-Commit` first-parent check, live verification + TOCTOU SHA-256,
/// three-light hard gate, Trailer validation, and conflict-free ODB merge).
#[derive(Debug)]
pub struct GatePolicyContext<'a> {
    pub branch_name: &'a str,
    pub main_head: &'a str,
    pub branch_head: &'a str,
    pub request: &'a ConfirmMergeRequest,
    pub report: &'a VerifyReport,
    pub diffs: &'a [FileDiffEntry],
}

/// Kernel Slot 2: LSM-style restrict-only policy hook for `MainGate`.
///
/// Implementations may ONLY tighten admission by returning `Err(reason)` to deny a merge
/// that the kernel would otherwise allow. They can NEVER override a kernel red light (`FAIL`),
/// bypass TOCTOU SHA-256 verification, or weaken any physical ledger invariant.
pub trait GatePolicy: Send + Sync {
    fn check_merge(&self, ctx: &GatePolicyContext<'_>) -> Result<(), String>;
}

impl<F> GatePolicy for F
where
    F: Fn(&GatePolicyContext<'_>) -> Result<(), String> + Send + Sync,
{
    fn check_merge(&self, ctx: &GatePolicyContext<'_>) -> Result<(), String> {
        (self)(ctx)
    }
}

/// Default kernel policy: imposes no extra distribution rules beyond kernel invariants.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopPolicy;

impl GatePolicy for NoopPolicy {
    fn check_merge(&self, _ctx: &GatePolicyContext<'_>) -> Result<(), String> {
        Ok(())
    }
}

/// Composable LSM-style chain of `GatePolicy` hooks: every policy must allow for merge to proceed.
#[derive(Clone, Default)]
pub struct PolicyChain {
    policies: Vec<Arc<dyn GatePolicy>>,
}

impl std::fmt::Debug for PolicyChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PolicyChain")
            .field("len", &self.policies.len())
            .finish()
    }
}

impl PolicyChain {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, policy: impl GatePolicy + 'static) -> &mut Self {
        self.policies.push(Arc::new(policy));
        self
    }

    pub fn with(mut self, policy: impl GatePolicy + 'static) -> Self {
        self.push(policy);
        self
    }
}

impl GatePolicy for PolicyChain {
    fn check_merge(&self, ctx: &GatePolicyContext<'_>) -> Result<(), String> {
        for policy in &self.policies {
            policy.check_merge(ctx)?;
        }
        Ok(())
    }
}
