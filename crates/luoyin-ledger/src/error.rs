use std::path::Path;

use thiserror::Error;

use crate::verify::VerifyReport;

/// Errors produced by `luoyin-ledger`.
#[derive(Debug, Error)]
pub enum LedgerError {
    #[error("受保护分支冲突：{0}")]
    ProtectedMainBranch(String),

    #[error("非法引用名称：{0}")]
    InvalidRefName(String),

    #[error("非法仓库路径：{0}")]
    InvalidPath(String),

    #[error("大小写不敏感路径碰撞：拟写入 '{candidate}' 与已有 '{existing}' 冲突")]
    CaseCollision { candidate: String, existing: String },

    #[error("工作分支 '{0}' 已存在")]
    BranchAlreadyExists(String),

    #[error("工作分支 '{0}' 不存在")]
    BranchNotFound(String),

    #[error("引用 '{0}' 不存在")]
    RefNotFound(String),

    #[error("引用 '{reference}' 发生并发 CAS 冲突（ReferenceOutOfDate）：{detail}")]
    ReferenceOutOfDate { reference: String, detail: String },

    #[error("main 主账本已发生外部漂移（预期 {expected}，实际 {actual}），请刷新后重试")]
    MainHeadDrifted { expected: String, actual: String },

    #[error("检测到 main 主账本外部非单调重写（ledger.lastKnownMain={last_known_main} 不是当前 main={current_main} 的祖先），硬阻断合入以防覆盖历史")]
    MainHistoryRewritten {
        last_known_main: String,
        current_main: String,
    },

    #[error("工作分支 '{branch}' 已发生变更（预期 {expected}，实际 {actual}），请刷新后重试")]
    BranchHeadDrifted {
        branch: String,
        expected: String,
        actual: String,
    },

    #[error("锁句柄权限被拒绝（PermissionDenied）：{action} ({path})：{detail}")]
    LockPermissionDenied {
        action: String,
        path: String,
        detail: String,
    },

    #[error("锁文件已存在（AlreadyExists）：{action} ({path})：{detail}")]
    LockAlreadyExists {
        action: String,
        path: String,
        detail: String,
    },

    #[error("红灯阻断（FAIL）：确定性验真存在失败项，禁止合入 main（{}）", .0.summary_trailer())]
    VerificationFailed(Box<VerifyReport>),

    #[error("黄灯告警（UNVERIFIED）：{}，需人类显式知情确认（acknowledge_unverified=true）后方可落印合入", .0.summary_trailer())]
    UnverifiedRequiresAcknowledgement(Box<VerifyReport>),

    #[error("策略钩子拒绝落印合入（GatePolicy）：{0}")]
    PolicyDenied(String),

    #[error("合并存在未决冲突，已中止：{}", .0.join(", "))]
    MergeConflict(Vec<String>),

    #[error("缺少共同祖先：{0}")]
    MissingMergeBase(String),

    #[error("Trailers 校验失败：{0}")]
    InvalidTrailer(String),

    #[error("红字冲正目标非法：{0}")]
    InvalidCorrectionTarget(String),

    #[error("账本配置非法：{0}")]
    InvalidConfig(String),

    #[error("序列化/反序列化失败：{0}")]
    Serialization(String),

    #[error("IO 错误：{0}")]
    Io(String),

    #[error("Git 操作失败（{context}）：{detail}")]
    Git { context: String, detail: String },
}

impl LedgerError {
    pub(crate) fn git(context: impl Into<String>, err: impl std::fmt::Display) -> Self {
        Self::Git {
            context: context.into(),
            detail: format!("{err:#}"),
        }
    }
}

pub(crate) fn is_must_not_exist_error(err: &gix::Error) -> bool {
    let msg = format!("{err:#}");
    msg.contains("already exists") || msg.contains("MustNotExist")
}

pub(crate) fn map_gix_ref_error(
    action: &str,
    reference: &str,
    path: &Path,
    err: gix::Error,
) -> LedgerError {
    if let Some(mapped) = try_map_lock_or_io_error(action, path, &err) {
        return mapped;
    }
    let detail = format!("{err:#}");
    if err.is_conflict()
        || detail.contains("ReferenceOutOfDate")
        || detail.contains("changed to")
    {
        return LedgerError::ReferenceOutOfDate {
            reference: reference.to_string(),
            detail,
        };
    }
    LedgerError::Git {
        context: format!("{action} ({reference})"),
        detail,
    }
}

pub(crate) fn map_gix_lock_error(
    action: &str,
    path: &Path,
    err: gix::Error,
) -> LedgerError {
    if let Some(mapped) = try_map_lock_or_io_error(action, path, &err) {
        return mapped;
    }
    LedgerError::Git {
        context: action.to_string(),
        detail: format!("{err:#}"),
    }
}

pub(crate) fn map_std_io_error(action: &str, path: &Path, err: std::io::Error) -> LedgerError {
    match err.kind() {
        std::io::ErrorKind::PermissionDenied => LedgerError::LockPermissionDenied {
            action: action.to_string(),
            path: path.display().to_string(),
            detail: err.to_string(),
        },
        std::io::ErrorKind::AlreadyExists => LedgerError::LockAlreadyExists {
            action: action.to_string(),
            path: path.display().to_string(),
            detail: err.to_string(),
        },
        _ => LedgerError::Io(format!("{action} ({}) 失败: {err}", path.display())),
    }
}

fn try_map_lock_or_io_error(
    action: &str,
    path: &Path,
    err: &gix::Error,
) -> Option<LedgerError> {
    let detail = format!("{err:#}");
    let mut saw_perm_denied = err.is_permission_denied();
    let mut saw_already_exists = false;

    for src in err.iter_errors() {
        let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(src);
        while let Some(e) = cur {
            if let Some(io_err) = e.downcast_ref::<std::io::Error>() {
                match io_err.kind() {
                    std::io::ErrorKind::PermissionDenied => saw_perm_denied = true,
                    std::io::ErrorKind::AlreadyExists => saw_already_exists = true,
                    _ => {}
                }
            }
            cur = e.source();
        }
    }

    if saw_perm_denied || detail.contains("Permission denied") {
        return Some(LedgerError::LockPermissionDenied {
            action: action.to_string(),
            path: path.display().to_string(),
            detail,
        });
    }
    if saw_already_exists
        || detail.contains("AlreadyExists")
        || detail.contains("lock already exists")
    {
        return Some(LedgerError::LockAlreadyExists {
            action: action.to_string(),
            path: path.display().to_string(),
            detail,
        });
    }
    None
}
