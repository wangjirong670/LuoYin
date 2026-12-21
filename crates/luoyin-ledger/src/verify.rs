use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::calc::evaluate_calc_expression;
use crate::date_diff::evaluate_date_diff;
use crate::source::SourceRoot;
use crate::source::quote::verify_quote;

/// Deterministic three-light verification status (never fail-open).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum CheckStatus {
    Pass,
    Unverified,
    Fail,
}

impl CheckStatus {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Unverified => "UNVERIFIED",
            Self::Fail => "FAIL",
        }
    }
}

impl fmt::Display for CheckStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Category of a deterministic check specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckKind {
    VerifyQuote,
    Calc,
    DateDiff,
    Custom,
}

/// Deterministic check specification recorded for a branch HEAD commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CheckSpec {
    VerifyQuote {
        id: String,
        rel_path: String,
        quote: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_sha256: Option<String>,
    },
    Calc {
        id: String,
        expression: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_result: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        precision: Option<usize>,
    },
    DateDiff {
        id: String,
        occurred_at: String,
        reference_date: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_days: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_range: Option<(i64, i64)>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_elapsed_days: Option<i64>,
    },
    Custom {
        id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_rel_path: Option<String>,
        #[serde(default)]
        payload: serde_json::Value,
    },
}

impl CheckSpec {
    pub fn id(&self) -> &str {
        match self {
            Self::VerifyQuote { id, .. }
            | Self::Calc { id, .. }
            | Self::DateDiff { id, .. }
            | Self::Custom { id, .. } => id,
        }
    }

    pub fn kind(&self) -> CheckKind {
        match self {
            Self::VerifyQuote { .. } => CheckKind::VerifyQuote,
            Self::Calc { .. } => CheckKind::Calc,
            Self::DateDiff { .. } => CheckKind::DateDiff,
            Self::Custom { .. } => CheckKind::Custom,
        }
    }

    pub fn source_rel_path(&self) -> Option<&str> {
        match self {
            Self::VerifyQuote { rel_path, .. } => Some(rel_path.as_str()),
            Self::Custom {
                source_rel_path, ..
            } => source_rel_path.as_deref(),
            Self::Calc { .. } | Self::DateDiff { .. } => None,
        }
    }
}

/// Evaluation outcome of a single `CheckSpec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub spec_id: String,
    pub kind: CheckKind,
    pub status: CheckStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_rel_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_excerpt: Option<String>,
}

/// Authoritative verification report bound to a branch HEAD commit OID and stored in `refs/notes/verify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyReport {
    pub branch_head: String,
    pub generated_at: String,
    pub check_specs: Vec<CheckSpec>,
    pub results: Vec<CheckResult>,
    pub pass_count: usize,
    pub unverified_count: usize,
    pub fail_count: usize,
    pub overall_status: CheckStatus,
    /// True when the evaluated `proposal.claims` snapshot was declared at an older branch HEAD.
    #[serde(default)]
    pub claims_stale: bool,
    pub report_sha256: String,
}

#[derive(Serialize)]
struct ReportDigestPayload<'a> {
    branch_head: &'a str,
    generated_at: &'a str,
    check_specs: &'a [CheckSpec],
    results: &'a [CheckResult],
    pass_count: usize,
    unverified_count: usize,
    fail_count: usize,
    overall_status: CheckStatus,
    claims_stale: bool,
}

impl VerifyReport {
    /// Construct a `VerifyReport` from evaluated `results`, enforcing three-light rules:
    /// - Any `Fail` -> overall `Fail`
    /// - Zero `Fail` and (`Unverified > 0` or `results.is_empty()`) -> overall `Unverified` (never fail-open)
    /// - All `Pass` with `results.len() >= 1` -> overall `Pass`
    pub fn from_results(
        branch_head: impl Into<String>,
        check_specs: Vec<CheckSpec>,
        results: Vec<CheckResult>,
    ) -> Self {
        let generated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
        Self::from_results_at(branch_head, generated_at, check_specs, results)
    }

    pub fn from_results_at(
        branch_head: impl Into<String>,
        generated_at: impl Into<String>,
        check_specs: Vec<CheckSpec>,
        results: Vec<CheckResult>,
    ) -> Self {
        let branch_head = branch_head.into();
        let generated_at = generated_at.into();
        let (pass_count, unverified_count, fail_count, overall_status) =
            summarize_results(&results);

        let mut report = Self {
            branch_head,
            generated_at,
            check_specs,
            results,
            pass_count,
            unverified_count,
            fail_count,
            overall_status,
            claims_stale: false,
            report_sha256: String::new(),
        };
        report.report_sha256 = report.compute_sha256();
        report
    }

    /// Mark a report whose non-empty `claims` snapshot was declared at an older HEAD as stale.
    /// A real `FAIL` remains `FAIL`; otherwise the report becomes honestly `UNVERIFIED`.
    pub fn mark_claims_stale(mut self) -> Self {
        self.claims_stale = true;
        if self.overall_status != CheckStatus::Fail {
            self.overall_status = CheckStatus::Unverified;
        }
        self.report_sha256 = self.compute_sha256();
        self
    }

    /// Returns `true` when zero deterministic checks were executed (`0/0/0`), i.e. a pure
    /// narrative record with no machine-checked assertions (still recorded as `UNVERIFIED`,
    /// never fail-open as `PASS`, while exempt from forced acknowledgement checkbox fatigue).
    pub fn is_no_checks(&self) -> bool {
        self.results.is_empty()
    }

    /// Format the `Verified-Summary` commit trailer value.
    pub fn summary_trailer(&self) -> String {
        let stale = if self.claims_stale {
            ", stale=true"
        } else {
            ""
        };
        format!(
            "{} (pass={}, unverified={}, fail={}{})",
            self.overall_status.as_str(),
            self.pass_count,
            self.unverified_count,
            self.fail_count,
            stale
        )
    }

    /// Re-check every source-backed item against live disk SHA-256 (TOCTOU guard).
    ///
    /// If a source file is missing, unreadable, or its live SHA-256 differs from the recorded
    /// `source_sha256`, ONLY that affected item is downgraded to `Unverified` (or remains `Fail`
    /// if it was already `Fail`, so a red light is never weakened into yellow!).
    pub fn apply_live_source_toctou_check(
        &self,
        live_source: Option<&dyn LiveSourceSha256>,
    ) -> Self {
        let mut updated_results = self.results.clone();
        let mut changed = false;

        for item in &mut updated_results {
            let Some(rel_path) = item.source_rel_path.as_deref() else {
                continue;
            };
            let Some(recorded_sha) = item.source_sha256.as_deref() else {
                if item.status == CheckStatus::Pass {
                    item.status = CheckStatus::Unverified;
                    item.detail = format!(
                        "{} [TOCTOU 复核降级：源核验项缺少 source_sha256 记录]",
                        item.detail
                    );
                    changed = true;
                }
                continue;
            };

            let live_check = match live_source {
                None => Err("未配置只读源目录，无法复核源文件实时 sha256".to_string()),
                Some(resolver) => resolver.live_sha256(rel_path),
            };

            match live_check {
                Ok(live_sha) if live_sha == recorded_sha => {}
                Ok(live_sha) => {
                    if item.status != CheckStatus::Fail {
                        item.status = CheckStatus::Unverified;
                    }
                    item.detail = format!(
                        "{} [源文件 '{rel_path}' 实时 sha256 已变更: 记录={recorded_sha}, 当前={live_sha}，原核验失效]",
                        item.detail
                    );
                    changed = true;
                }
                Err(reason) => {
                    if item.status != CheckStatus::Fail {
                        item.status = CheckStatus::Unverified;
                    }
                    item.detail = format!("{} [源文件复核失效: {reason}]", item.detail);
                    changed = true;
                }
            }
        }

        if !changed {
            return self.clone();
        }

        let (pass_count, unverified_count, fail_count, overall_status) =
            summarize_results(&updated_results);
        let mut downgraded = Self {
            branch_head: self.branch_head.clone(),
            generated_at: self.generated_at.clone(),
            check_specs: self.check_specs.clone(),
            results: updated_results,
            pass_count,
            unverified_count,
            fail_count,
            overall_status: if self.claims_stale && overall_status != CheckStatus::Fail {
                CheckStatus::Unverified
            } else {
                overall_status
            },
            claims_stale: self.claims_stale,
            report_sha256: String::new(),
        };
        downgraded.report_sha256 = downgraded.compute_sha256();
        downgraded
    }

    pub fn verify_digest_integrity(&self) -> bool {
        self.report_sha256 == self.compute_sha256()
    }

    fn compute_sha256(&self) -> String {
        let payload = ReportDigestPayload {
            branch_head: &self.branch_head,
            generated_at: &self.generated_at,
            check_specs: &self.check_specs,
            results: &self.results,
            pass_count: self.pass_count,
            unverified_count: self.unverified_count,
            fail_count: self.fail_count,
            overall_status: self.overall_status,
            claims_stale: self.claims_stale,
        };
        let bytes = serde_json::to_vec(&payload).unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        format!("{:x}", hasher.finalize())
    }
}

fn summarize_results(results: &[CheckResult]) -> (usize, usize, usize, CheckStatus) {
    let mut pass_count = 0usize;
    let mut unverified_count = 0usize;
    let mut fail_count = 0usize;

    for r in results {
        match r.status {
            CheckStatus::Pass => pass_count += 1,
            CheckStatus::Unverified => unverified_count += 1,
            CheckStatus::Fail => fail_count += 1,
        }
    }

    let overall = if fail_count > 0 {
        CheckStatus::Fail
    } else if unverified_count > 0 || results.is_empty() {
        CheckStatus::Unverified
    } else {
        CheckStatus::Pass
    };

    (pass_count, unverified_count, fail_count, overall)
}

/// Thin live-disk source SHA-256 lookup abstraction used during TOCTOU re-checks.
pub trait LiveSourceSha256: Send + Sync {
    fn live_sha256(&self, rel_path: &str) -> Result<String, String>;
}

impl LiveSourceSha256 for Path {
    fn live_sha256(&self, rel_path: &str) -> Result<String, String> {
        resolve_safe_source_path(self, rel_path).and_then(|full_path| {
            compute_file_sha256(&full_path)
                .map_err(|e| format!("读取源文件 '{rel_path}' 失败: {e}"))
        })
    }
}

impl LiveSourceSha256 for PathBuf {
    fn live_sha256(&self, rel_path: &str) -> Result<String, String> {
        self.as_path().live_sha256(rel_path)
    }
}

/// Kernel Slot 1: Pure synchronous deterministic `CheckEvaluator`.
pub trait CheckEvaluator: Send + Sync {
    fn evaluate(&self, spec: &CheckSpec) -> CheckResult;
}

impl<F> CheckEvaluator for F
where
    F: Fn(&CheckSpec) -> CheckResult + Send + Sync,
{
    fn evaluate(&self, spec: &CheckSpec) -> CheckResult {
        (self)(spec)
    }
}

/// Pure synchronous handler registered for a named `CheckSpec::Custom` check.
pub trait CustomCheckHandler: Send + Sync {
    fn evaluate_custom(
        &self,
        id: &str,
        name: &str,
        source_rel_path: Option<&str>,
        payload: &serde_json::Value,
        source_root: Option<&SourceRoot>,
    ) -> CheckResult;
}

impl<F> CustomCheckHandler for F
where
    F: Fn(&str, &str, Option<&str>, &serde_json::Value, Option<&SourceRoot>) -> CheckResult
        + Send
        + Sync,
{
    fn evaluate_custom(
        &self,
        id: &str,
        name: &str,
        source_rel_path: Option<&str>,
        payload: &serde_json::Value,
        source_root: Option<&SourceRoot>,
    ) -> CheckResult {
        (self)(id, name, source_rel_path, payload, source_root)
    }
}

/// Built-in composable `CheckEvaluator` combining the three kernel axiom drivers
/// (`VerifyQuote`, `Calc`, `DateDiff`) with optional downstream `CheckSpec::Custom` handlers.
///
/// Unregistered `CheckSpec::Custom` specs honestly evaluate to `CheckStatus::Unverified`
/// (never fail-open).
#[derive(Clone, Default)]
pub struct CompositeCheckEvaluator {
    source_root: Option<SourceRoot>,
    custom_handlers: HashMap<String, Arc<dyn CustomCheckHandler>>,
}

impl fmt::Debug for CompositeCheckEvaluator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompositeCheckEvaluator")
            .field("source_root", &self.source_root)
            .field(
                "custom_handlers",
                &self.custom_handlers.keys().collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl CompositeCheckEvaluator {
    pub fn new(source_root: Option<SourceRoot>) -> Self {
        Self {
            source_root,
            custom_handlers: HashMap::new(),
        }
    }

    pub fn source_root(&self) -> Option<&SourceRoot> {
        self.source_root.as_ref()
    }

    /// Register a deterministic custom evaluator for `CheckSpec::Custom { name, .. }`.
    pub fn register_custom(
        &mut self,
        name: impl Into<String>,
        handler: impl CustomCheckHandler + 'static,
    ) -> &mut Self {
        self.custom_handlers.insert(name.into(), Arc::new(handler));
        self
    }

    /// Builder-style registration of a deterministic custom evaluator.
    pub fn with_custom(
        mut self,
        name: impl Into<String>,
        handler: impl CustomCheckHandler + 'static,
    ) -> Self {
        self.register_custom(name, handler);
        self
    }
}

impl CheckEvaluator for CompositeCheckEvaluator {
    fn evaluate(&self, spec: &CheckSpec) -> CheckResult {
        match spec {
            CheckSpec::VerifyQuote {
                id,
                rel_path,
                quote,
                expected_sha256,
            } => {
                let Some(resolved_root) = self.source_root.as_ref() else {
                    return CheckResult {
                        spec_id: id.clone(),
                        kind: CheckKind::VerifyQuote,
                        status: CheckStatus::Unverified,
                        source_rel_path: Some(rel_path.clone()),
                        source_sha256: None,
                        detail: "未配置只读源目录，无法核验引文".into(),
                        context_excerpt: None,
                    };
                };
                let v = verify_quote(resolved_root, rel_path, quote, expected_sha256.as_deref());
                let context_excerpt = v.format_context_excerpt();
                CheckResult {
                    spec_id: id.clone(),
                    kind: CheckKind::VerifyQuote,
                    status: v.status,
                    source_rel_path: Some(v.rel_path),
                    source_sha256: v.source_sha256,
                    detail: v.detail,
                    context_excerpt,
                }
            }
            CheckSpec::Calc {
                id,
                expression,
                expected_result,
                precision,
            } => match evaluate_calc_expression(expression, *precision) {
                Ok(eval) => {
                    let matches_expected = match expected_result {
                        Some(exp) => match exp.trim().parse::<f64>() {
                            Ok(exp_val) => (eval.value - exp_val).abs() < 1e-9,
                            Err(_) => eval.formatted == exp.trim(),
                        },
                        None => true,
                    };
                    if matches_expected {
                        CheckResult {
                            spec_id: id.clone(),
                            kind: CheckKind::Calc,
                            status: CheckStatus::Pass,
                            source_rel_path: None,
                            source_sha256: None,
                            detail: format!("{} = {}", eval.expression, eval.formatted),
                            context_excerpt: None,
                        }
                    } else {
                        CheckResult {
                            spec_id: id.clone(),
                            kind: CheckKind::Calc,
                            status: CheckStatus::Fail,
                            source_rel_path: None,
                            source_sha256: None,
                            detail: format!(
                                "算式 {} 计算结果为 {}，与预期 {} 不符",
                                eval.expression,
                                eval.formatted,
                                expected_result.as_deref().unwrap_or("")
                            ),
                            context_excerpt: None,
                        }
                    }
                }
                Err(e) => CheckResult {
                    spec_id: id.clone(),
                    kind: CheckKind::Calc,
                    status: CheckStatus::Fail,
                    source_rel_path: None,
                    source_sha256: None,
                    detail: format!("算式 '{expression}' 无法求值: {e}"),
                    context_excerpt: None,
                },
            },
            CheckSpec::DateDiff {
                id,
                occurred_at,
                reference_date,
                window_days,
                window_range,
                expected_elapsed_days,
            } => {
                let range_arr = window_range.map(|(a, b)| [a, b]);
                match evaluate_date_diff(
                    occurred_at,
                    Some(reference_date.as_str()),
                    *window_days,
                    range_arr,
                ) {
                    Ok(eval) => {
                        let (status, detail) = match expected_elapsed_days {
                            Some(expected) if eval.elapsed_days != *expected => (
                                CheckStatus::Fail,
                                format!(
                                    "{} -> {} : 实际相距 {} 天，与声明 {} 天不符（{}）",
                                    eval.occurred_date,
                                    eval.reference_date,
                                    eval.elapsed_days,
                                    expected,
                                    eval.status_label
                                ),
                            ),
                            _ => (
                                CheckStatus::Pass,
                                format!(
                                    "{} -> {} : {}",
                                    eval.occurred_date, eval.reference_date, eval.status_label
                                ),
                            ),
                        };
                        CheckResult {
                            spec_id: id.clone(),
                            kind: CheckKind::DateDiff,
                            status,
                            source_rel_path: None,
                            source_sha256: None,
                            detail,
                            context_excerpt: None,
                        }
                    }
                    Err(e) => CheckResult {
                        spec_id: id.clone(),
                        kind: CheckKind::DateDiff,
                        status: CheckStatus::Fail,
                        source_rel_path: None,
                        source_sha256: None,
                        detail: format!("日期差计算失败: {e}"),
                        context_excerpt: None,
                    },
                }
            }
            CheckSpec::Custom {
                id,
                name,
                source_rel_path,
                payload,
            } => {
                if let Some(handler) = self.custom_handlers.get(name) {
                    let mut result = handler.evaluate_custom(
                        id,
                        name,
                        source_rel_path.as_deref(),
                        payload,
                        self.source_root.as_ref(),
                    );
                    // Enforce kernel contract identity fields regardless of handler output.
                    result.spec_id = id.clone();
                    result.kind = CheckKind::Custom;
                    if result.source_rel_path.is_none() {
                        result.source_rel_path = source_rel_path.clone();
                    }
                    result
                } else {
                    CheckResult {
                        spec_id: id.clone(),
                        kind: CheckKind::Custom,
                        status: CheckStatus::Unverified,
                        source_rel_path: source_rel_path.clone(),
                        source_sha256: None,
                        detail: format!("未注册自定义核验器 '{name}'，诚实标为 UNVERIFIED"),
                        context_excerpt: None,
                    }
                }
            }
        }
    }
}

/// Conservative fallback evaluator that marks every check `Unverified` (never fail-open).
#[derive(Debug, Default, Clone, Copy)]
pub struct UnverifiedFallbackEvaluator;

impl CheckEvaluator for UnverifiedFallbackEvaluator {
    fn evaluate(&self, spec: &CheckSpec) -> CheckResult {
        CheckResult {
            spec_id: spec.id().to_string(),
            kind: spec.kind(),
            status: CheckStatus::Unverified,
            source_rel_path: spec.source_rel_path().map(ToOwned::to_owned),
            source_sha256: None,
            detail: "尚未接入确定性核验器，诚实标为 UNVERIFIED".to_string(),
            context_excerpt: None,
        }
    }
}

/// Safely resolve `rel_path` under `source_root` without directory traversal.
pub fn resolve_safe_source_path(source_root: &Path, rel_path: &str) -> Result<PathBuf, String> {
    if rel_path.trim().is_empty() {
        return Err("源相对路径不能为空".to_string());
    }
    let rel = Path::new(rel_path);
    if rel.is_absolute() {
        return Err(format!("源路径 '{rel_path}' 必须为相对路径"));
    }
    for comp in rel.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("源路径 '{rel_path}' 存在越界路径段"));
            }
        }
    }

    let canon_root = dunce::canonicalize(source_root)
        .map_err(|e| format!("无法解析源目录 '{}': {e}", source_root.display()))?;
    let candidate = canon_root.join(rel);
    let canon_target = dunce::canonicalize(&candidate)
        .map_err(|e| format!("无法访问源文件 '{rel_path}': {e}"))?;
    if !canon_target.starts_with(&canon_root) {
        return Err(format!("源路径 '{rel_path}' 逃逸出只读源目录"));
    }
    Ok(canon_target)
}

/// Compute lowercase hex SHA-256 of raw disk file bytes.
pub fn compute_file_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn check_spec_rejects_unknown_fields_instead_of_silently_dropping() {
        // Misnamed `result` instead of `expected_result` on `calc` must fail explicitly.
        let bad_calc = json!({
            "kind": "calc",
            "id": "c1",
            "expression": "1 + 1",
            "result": "2"
        });
        assert!(
            serde_json::from_value::<CheckSpec>(bad_calc).is_err(),
            "calc with unknown field `result` must be rejected"
        );

        // Misnamed `elapsed_days` instead of `expected_elapsed_days` on `date_diff` must fail explicitly.
        let bad_date = json!({
            "kind": "date_diff",
            "id": "d1",
            "occurred_at": "2026-01-01",
            "reference_date": "2026-01-10",
            "elapsed_days": 9
        });
        assert!(
            serde_json::from_value::<CheckSpec>(bad_date).is_err(),
            "date_diff with unknown field `elapsed_days` must be rejected"
        );

        // Unknown field on `verify_quote` must fail explicitly.
        let bad_quote = json!({
            "kind": "verify_quote",
            "id": "q1",
            "rel_path": "doc.txt",
            "quote": "exact",
            "extra_field": true
        });
        assert!(serde_json::from_value::<CheckSpec>(bad_quote).is_err());

        // All 4 canonical variants remain 100% compatible.
        let ok_specs = vec![
            json!({
                "kind": "verify_quote",
                "id": "q1",
                "rel_path": "doc.txt",
                "quote": "exact",
                "expected_sha256": "abc"
            }),
            json!({
                "kind": "calc",
                "id": "c1",
                "expression": "10 * 2",
                "expected_result": "20",
                "precision": 0
            }),
            json!({
                "kind": "date_diff",
                "id": "d1",
                "occurred_at": "2026-01-01",
                "reference_date": "2026-01-10",
                "window_days": 30,
                "window_range": [0, 30],
                "expected_elapsed_days": 9
            }),
            json!({
                "kind": "custom",
                "id": "x1",
                "name": "rule_a",
                "source_rel_path": "doc.txt",
                "payload": { "k": 1 }
            }),
        ];
        for item in ok_specs {
            assert!(
                serde_json::from_value::<CheckSpec>(item.clone()).is_ok(),
                "canonical CheckSpec must deserialize cleanly: {item}"
            );
        }
    }
}
