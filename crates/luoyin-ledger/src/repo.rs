use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use chrono::Utc;
use gix::bstr::ByteSlice;
use gix::refs::transaction::{PreviousValue, RefEdit};
use gix::refs::{FullName, Target};
use serde::{Deserialize, Serialize};

use crate::abi::{
    ActorIdentity, DEFAULT_ACTOR_EMAIL, DEFAULT_ACTOR_NAME, DEFAULT_LOCK_TIMEOUT_MS, LedgerId,
    MAIN_REF_NAME, read_last_known_main, read_or_init_ledger_id, write_last_known_main,
};
use crate::branch::{
    BranchHandle, MergeProposalDraft, TreeFileEntry, collect_commit_files,
    load_merge_proposal_draft_for_branch, read_blob_from_commit, remove_proposal_draft_if_exists,
    validate_repo_relative_path, validate_working_branch_name,
};
use crate::error::{
    LedgerError, is_must_not_exist_error, map_gix_lock_error, map_gix_ref_error, map_std_io_error,
};
use crate::main_gate::{FileDiffEntry, MainGate, compute_tree_diffs, resolve_ref_oid};
use crate::notes::read_verify_note;
use crate::timeline::{TimelineEntry, project_event_timeline, project_posting_timeline};
use crate::trailers::{ParsedPostingTrailers, parse_posting_trailers};
use crate::verify::VerifyReport;

/// Metadata for a leftover `.lock` file detected under `.git/refs/` or `.git/packed-refs.lock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleLockFile {
    pub path: PathBuf,
    pub age_secs: Option<u64>,
    pub guidance: String,
}

/// Summary of an existing local branch in the ledger repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchInfo {
    pub name: String,
    pub full_ref: String,
    pub head_oid: String,
    pub is_main: bool,
}

/// Read-only tree diff of a working branch HEAD against `main` HEAD, plus draft proposal status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchDiffAgainstMain {
    pub branch: String,
    pub main_head: String,
    pub branch_head: String,
    pub diffs: Vec<FileDiffEntry>,
    pub proposal: Option<MergeProposalDraft>,
    pub proposal_stale: bool,
}

/// Summary of a posting commit along `main`'s first-parent chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MainCommitSummary {
    pub commit_oid: String,
    pub parent_oids: Vec<String>,
    pub subject: String,
    pub raw_message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trailers: Option<ParsedPostingTrailers>,
}

/// Monotonicity check outcome comparing `refs/heads/main` against `ledger.lastKnownMain`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MainMonotonicityStatus {
    Unchecked,
    Monotonic {
        last_known_main: String,
        current_main: String,
    },
    ExternalRewriteDetected {
        last_known_main: String,
        current_main: String,
        warning: String,
    },
}

/// Pure-Rust synchronous `gix` fact-ledger repository handle.
///
/// Splits write capabilities into Ring 3 `BranchHandle` (non-`main` branches only)
/// and Ring 0 `MainGate` (human-only posting to `refs/heads/main`).
#[derive(Clone)]
pub struct LedgerRepo {
    repo: Arc<gix::ThreadSafeRepository>,
    repo_dir: PathBuf,
    git_dir: PathBuf,
    ledger_id: LedgerId,
    default_actor: ActorIdentity,
    stale_lock_files: Vec<StaleLockFile>,
    main_monotonicity: MainMonotonicityStatus,
}

impl std::fmt::Debug for LedgerRepo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LedgerRepo")
            .field("repo_dir", &self.repo_dir)
            .field("git_dir", &self.git_dir)
            .field("ledger_id", &self.ledger_id)
            .finish()
    }
}

impl LedgerRepo {
    /// Initialize a new ledger repository at `dir` with isolated config, `init.defaultBranch=main`,
    /// `core.filesRefLockTimeout=2000`, an initial root commit on `refs/heads/main`, and
    /// persistent `ledger.id` / `ledger.lastKnownMain` keys in `.git/config`.
    pub fn init(dir: impl AsRef<Path>) -> Result<Self, LedgerError> {
        Self::init_with_actor(dir, ActorIdentity::default())
    }

    /// Initialize a new ledger repository using an explicit default commit actor identity.
    pub fn init_with_actor(
        dir: impl AsRef<Path>,
        actor: ActorIdentity,
    ) -> Result<Self, LedgerError> {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir)
            .map_err(|e| map_std_io_error("创建账本目录", dir, e))?;

        let open_opts = isolated_open_options_for(&actor);
        let ts_repo = gix::ThreadSafeRepository::init_opts(
            dir,
            gix::create::Kind::WithWorktree,
            gix::create::Options::default(),
            open_opts,
        )
        .map_err(|err| map_gix_lock_error("初始化账本仓库", dir, err))?;

        let mut repo = ts_repo.to_thread_local();

        if repo
            .try_find_reference(MAIN_REF_NAME)
            .map_err(|err| LedgerError::git("检查 main 引用失败", err))?
            .is_none()
        {
            let empty_tree_id = repo.empty_tree().id;
            let sig_owned = actor.to_gix_signature(Utc::now().timestamp());
            let mut time_buf = gix::date::parse::TimeBuf::default();
            let sig = sig_owned.to_ref(&mut time_buf);
            let init_commit_id = repo
                .new_commit_as(
                    sig,
                    sig,
                    "Initialize fact ledger",
                    empty_tree_id,
                    Vec::<gix::ObjectId>::new(),
                )
                .map_err(|err| LedgerError::git("创建 main 初始提交失败", err))?
                .id;

            let main_full = FullName::try_from(MAIN_REF_NAME)
                .map_err(|e| LedgerError::InvalidRefName(format!("main 引用名非法: {e}")))?;
            let edit = RefEdit::update(
                main_full,
                init_commit_id,
                PreviousValue::MustNotExist,
                "init: create main",
            );
            repo.edit_references_as([edit], Some(sig)).map_err(|err| {
                map_gix_ref_error("创建 main 初始引用", MAIN_REF_NAME, repo.git_dir(), err)
            })?;
            write_last_known_main(&mut repo, init_commit_id)?;
        }

        let ledger_id = read_or_init_ledger_id(&mut repo)?;
        let repo_dir = dunce::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let git_dir =
            dunce::canonicalize(repo.git_dir()).unwrap_or_else(|_| repo.git_dir().to_path_buf());
        let stale_lock_files = inspect_stale_locks(&git_dir);
        let main_monotonicity = check_main_monotonicity_inner(&repo)?;

        let reloaded_ts =
            gix::ThreadSafeRepository::open_opts(&repo_dir, isolated_open_options_for(&actor))
                .map_err(|err| map_gix_lock_error("重新打开账本仓库", &repo_dir, err))?;

        Ok(Self {
            repo: Arc::new(reloaded_ts),
            repo_dir,
            git_dir,
            ledger_id,
            default_actor: actor,
            stale_lock_files,
            main_monotonicity,
        })
    }

    /// Open an existing ledger repository at `dir` using isolated options.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, LedgerError> {
        Self::open_with_actor(dir, ActorIdentity::default())
    }

    /// Open an existing ledger repository with an explicit default commit actor identity.
    pub fn open_with_actor(
        dir: impl AsRef<Path>,
        actor: ActorIdentity,
    ) -> Result<Self, LedgerError> {
        let dir = dir.as_ref();
        let ts_repo =
            gix::ThreadSafeRepository::open_opts(dir, isolated_open_options_for(&actor))
                .map_err(|err| map_gix_lock_error("打开账本仓库", dir, err))?;
        let mut repo = ts_repo.to_thread_local();
        let ledger_id = read_or_init_ledger_id(&mut repo)?;
        let repo_dir = dunce::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let git_dir =
            dunce::canonicalize(repo.git_dir()).unwrap_or_else(|_| repo.git_dir().to_path_buf());
        let stale_lock_files = inspect_stale_locks(&git_dir);
        let main_monotonicity = check_main_monotonicity_inner(&repo)?;

        let reloaded_ts =
            gix::ThreadSafeRepository::open_opts(&repo_dir, isolated_open_options_for(&actor))
                .map_err(|err| map_gix_lock_error("加载账本仓库", &repo_dir, err))?;

        Ok(Self {
            repo: Arc::new(reloaded_ts),
            repo_dir,
            git_dir,
            ledger_id,
            default_actor: actor,
            stale_lock_files,
            main_monotonicity,
        })
    }

    pub fn ledger_id(&self) -> LedgerId {
        self.ledger_id
    }

    pub fn repo_dir(&self) -> &Path {
        &self.repo_dir
    }

    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    pub fn default_actor(&self) -> &ActorIdentity {
        &self.default_actor
    }

    pub fn stale_lock_files(&self) -> &[StaleLockFile] {
        &self.stale_lock_files
    }

    pub fn main_monotonicity(&self) -> &MainMonotonicityStatus {
        &self.main_monotonicity
    }

    /// Refresh stale lock inspection and main monotonicity status on demand.
    pub fn refresh_diagnostics(&mut self) -> Result<(), LedgerError> {
        self.stale_lock_files = inspect_stale_locks(&self.git_dir);
        let repo = self.repo.to_thread_local();
        self.main_monotonicity = check_main_monotonicity_inner(&repo)?;
        Ok(())
    }

    /// Resolve current `refs/heads/main` commit OID.
    pub fn main_head_oid(&self) -> Result<gix::ObjectId, LedgerError> {
        let repo = self.repo.to_thread_local();
        resolve_ref_oid(&repo, MAIN_REF_NAME)
    }

    /// Create a new non-`main` working branch pointing to `from_main_oid`.
    pub fn create_branch(
        &self,
        name: &str,
        from_main_oid: gix::ObjectId,
    ) -> Result<BranchHandle, LedgerError> {
        let full_ref = validate_working_branch_name(name)?;
        let repo = self.repo.to_thread_local();

        if repo
            .try_find_reference(full_ref.as_ref())
            .map_err(|err| LedgerError::git("检查工作分支是否存在失败", err))?
            .is_some()
        {
            return Err(LedgerError::BranchAlreadyExists(name.to_string()));
        }

        repo.find_commit(from_main_oid)
            .map_err(|err| LedgerError::git("校验分支起点提交失败", err))?;

        let sig_owned = self.default_actor.to_gix_signature(Utc::now().timestamp());
        let mut time_buf = gix::date::parse::TimeBuf::default();
        let sig = sig_owned.to_ref(&mut time_buf);
        let edit = RefEdit::update(
            full_ref.clone(),
            from_main_oid,
            PreviousValue::MustNotExist,
            format!("create-branch: {name}"),
        );

        let full_str = full_ref.as_bstr().to_str_lossy().into_owned();
        repo.edit_references_as([edit], Some(sig)).map_err(|err| {
            if is_must_not_exist_error(&err) {
                LedgerError::BranchAlreadyExists(name.to_string())
            } else {
                map_gix_ref_error("创建工作分支", &full_str, &self.git_dir, err)
            }
        })?;

        BranchHandle::open_existing(
            Arc::clone(&self.repo),
            self.git_dir.clone(),
            name,
            self.default_actor.clone(),
        )
    }

    /// Obtain a Ring 3 `BranchHandle` for an existing working branch (rejects `main`).
    pub fn branch_handle(&self, name: &str) -> Result<BranchHandle, LedgerError> {
        BranchHandle::open_existing(
            Arc::clone(&self.repo),
            self.git_dir.clone(),
            name,
            self.default_actor.clone(),
        )
    }

    /// Atomically delete a non-`main` working branch ref with CAS and remove its proposal draft.
    pub fn delete_branch(&self, name: &str) -> Result<(), LedgerError> {
        let full_ref = validate_working_branch_name(name)?;
        let repo = self.repo.to_thread_local();
        let full_str = full_ref.as_bstr().to_str_lossy().into_owned();
        let current_oid = resolve_ref_oid(&repo, &full_str).map_err(|err| match err {
            LedgerError::RefNotFound(_) => LedgerError::BranchNotFound(name.to_string()),
            other => other,
        })?;

        let sig_owned = self.default_actor.to_gix_signature(Utc::now().timestamp());
        let mut time_buf = gix::date::parse::TimeBuf::default();
        let sig = sig_owned.to_ref(&mut time_buf);
        let delete_edit = RefEdit::delete(
            full_ref,
            PreviousValue::MustExistAndMatch(Target::Object(current_oid)),
        );
        repo.edit_references_as([delete_edit], Some(sig))
            .map_err(|err| map_gix_ref_error("删除工作分支", &full_str, &self.git_dir, err))?;
        remove_proposal_draft_if_exists(&self.git_dir, name);
        Ok(())
    }

    /// Obtain the Ring 0 human-only `MainGate` (MUST NEVER enter LLM tool paths).
    pub fn main_gate(&self) -> MainGate {
        MainGate::new(
            Arc::clone(&self.repo),
            self.git_dir.clone(),
            self.default_actor.clone(),
        )
    }

    /// List all local branches (`refs/heads/*`) with raw UTF-8 names.
    pub fn list_branches(&self) -> Result<Vec<BranchInfo>, LedgerError> {
        let repo = self.repo.to_thread_local();
        let refs = repo
            .references()
            .map_err(|err| LedgerError::git("枚举分支引用失败", err))?;
        let iter = refs
            .local_branches()
            .map_err(|err| LedgerError::git("读取本地分支列表失败", err))?;

        let mut out = Vec::new();
        for item in iter {
            let mut r = item.map_err(|err| LedgerError::git("读取分支引用项失败", err))?;
            let full_ref = r.name().as_bstr().to_str_lossy().into_owned();
            let name = full_ref
                .strip_prefix("refs/heads/")
                .unwrap_or(&full_ref)
                .to_string();
            let head_oid = r
                .peel_to_id()
                .map_err(|err| LedgerError::git("解析分支提交失败", err))?
                .to_string();
            let is_main = full_ref == MAIN_REF_NAME;
            out.push(BranchInfo {
                name,
                full_ref,
                head_oid,
                is_main,
            });
        }
        out.sort_by(|a, b| b.is_main.cmp(&a.is_main).then_with(|| a.name.cmp(&b.name)));
        Ok(out)
    }

    /// Generate the next available default working branch name (`<prefix>-YYYYMMDD`, then `-2`, `-3`, ...).
    pub fn next_default_branch_name(&self, prefix: &str) -> String {
        let clean_prefix = if prefix.trim().is_empty() {
            "draft"
        } else {
            prefix.trim()
        };
        let base = format!("{clean_prefix}-{}", chrono::Local::now().format("%Y%m%d"));
        let existing: HashSet<String> = self
            .list_branches()
            .unwrap_or_default()
            .into_iter()
            .map(|b| b.name)
            .collect();
        if !existing.contains(&base) {
            return base;
        }
        let mut idx = 2usize;
        loop {
            let candidate = format!("{base}-{idx}");
            if !existing.contains(&candidate) {
                return candidate;
            }
            idx += 1;
        }
    }

    /// List all files on `refs/heads/main` with raw UTF-8 paths.
    pub fn list_main_files(&self) -> Result<Vec<TreeFileEntry>, LedgerError> {
        let repo = self.repo.to_thread_local();
        let main_oid = resolve_ref_oid(&repo, MAIN_REF_NAME)?;
        collect_commit_files(&repo, main_oid)
    }

    /// Read a file from `refs/heads/main`.
    pub fn read_main_file(&self, rel_path: &str) -> Result<Option<Vec<u8>>, LedgerError> {
        let clean = validate_repo_relative_path(rel_path)?;
        let repo = self.repo.to_thread_local();
        let main_oid = resolve_ref_oid(&repo, MAIN_REF_NAME)?;
        read_blob_from_commit(&repo, main_oid, &clean)
    }

    /// Read a file from any specific commit OID.
    pub fn read_file_at_commit(
        &self,
        commit_oid: gix::ObjectId,
        rel_path: &str,
    ) -> Result<Option<Vec<u8>>, LedgerError> {
        let clean = validate_repo_relative_path(rel_path)?;
        let repo = self.repo.to_thread_local();
        read_blob_from_commit(&repo, commit_oid, &clean)
    }

    /// Pure read-only tree diff of `branch_name` HEAD against `main` HEAD, plus draft proposal status.
    pub fn branch_diff_against_main(
        &self,
        branch_name: &str,
    ) -> Result<BranchDiffAgainstMain, LedgerError> {
        let branch_ref = validate_working_branch_name(branch_name)?;
        let branch_ref_str = branch_ref.as_bstr().to_str_lossy().into_owned();
        let repo = self.repo.to_thread_local();
        let main_oid = resolve_ref_oid(&repo, MAIN_REF_NAME)?;
        let branch_oid = resolve_ref_oid(&repo, &branch_ref_str).map_err(|err| match err {
            LedgerError::RefNotFound(_) => LedgerError::BranchNotFound(branch_name.to_string()),
            other => other,
        })?;
        let main_tree = repo
            .find_commit(main_oid)
            .map_err(|err| LedgerError::git("读取 main 提交失败", err))?
            .tree()
            .map_err(|err| LedgerError::git("读取 main 树失败", err))?;
        let branch_tree = repo
            .find_commit(branch_oid)
            .map_err(|err| LedgerError::git("读取工作分支提交失败", err))?
            .tree()
            .map_err(|err| LedgerError::git("读取工作分支树失败", err))?;
        let diffs = compute_tree_diffs(&repo, &main_tree, &branch_tree)?;
        let branch_head = branch_oid.to_string();
        let proposal = load_merge_proposal_draft_for_branch(&self.git_dir, branch_name)?;
        let proposal_stale = proposal
            .as_ref()
            .is_some_and(|draft| !draft.claims.is_empty() && draft.declared_at_head != branch_head);
        Ok(BranchDiffAgainstMain {
            branch: branch_name.to_string(),
            main_head: main_oid.to_string(),
            branch_head,
            diffs,
            proposal,
            proposal_stale,
        })
    }

    /// Walk `main`'s first-parent chain to return posting history (newest-first) with parsed Trailers.
    pub fn main_first_parent_history(
        &self,
        limit: usize,
    ) -> Result<Vec<MainCommitSummary>, LedgerError> {
        let repo = self.repo.to_thread_local();
        let main_oid = resolve_ref_oid(&repo, MAIN_REF_NAME)?;
        let mut cursor = Some(main_oid);
        let mut out = Vec::new();

        while let Some(oid) = cursor {
            if out.len() >= limit {
                break;
            }
            let commit = repo
                .find_commit(oid)
                .map_err(|err| LedgerError::git("读取 main 历史提交失败", err))?;
            let decoded = commit
                .decode()
                .map_err(|err| LedgerError::git("解码提交对象失败", err))?;
            let raw_message = decoded.message.to_str_lossy().into_owned();
            let subject = decoded.message_summary().to_str_lossy().into_owned();
            let trailers = parse_posting_trailers(decoded.message.as_ref())?;
            let parent_oids: Vec<String> = commit.parent_ids().map(|id| id.to_string()).collect();
            let next_first_parent = commit.parent_ids().next().map(|id| id.detach());

            out.push(MainCommitSummary {
                commit_oid: oid.to_string(),
                parent_oids,
                subject,
                raw_message,
                trailers,
            });
            cursor = next_first_parent;
        }
        Ok(out)
    }

    /// Read-only business event timeline projection ordered by `Occurred-At` ascending.
    pub fn event_timeline(&self) -> Result<Vec<TimelineEntry>, LedgerError> {
        let history = self.main_first_parent_history(usize::MAX)?;
        project_event_timeline(&history)
    }

    /// Read-only human posting timeline projection ordered by `Confirmed-At` ascending.
    pub fn posting_timeline(&self) -> Result<Vec<TimelineEntry>, LedgerError> {
        let history = self.main_first_parent_history(usize::MAX)?;
        project_posting_timeline(&history)
    }

    /// Read any verification report attached to `commit_oid` from `refs/notes/verify`.
    pub fn read_verify_note_for_commit(
        &self,
        commit_oid: gix::ObjectId,
    ) -> Result<Option<VerifyReport>, LedgerError> {
        let repo = self.repo.to_thread_local();
        read_verify_note(&repo, commit_oid)
    }

    /// Explicitly update `ledger.lastKnownMain` to the provided `main` OID.
    pub fn record_last_known_main(&mut self, main_oid: gix::ObjectId) -> Result<(), LedgerError> {
        let mut repo = self.repo.to_thread_local();
        write_last_known_main(&mut repo, main_oid)?;
        self.main_monotonicity = check_main_monotonicity_inner(&repo)?;
        Ok(())
    }

    /// Check `is_ancestor(ancestor_oid, descendant_oid)` explicitly.
    pub fn is_ancestor(
        &self,
        ancestor_oid: gix::ObjectId,
        descendant_oid: gix::ObjectId,
    ) -> Result<bool, LedgerError> {
        let repo = self.repo.to_thread_local();
        repo.is_ancestor(ancestor_oid, descendant_oid)
            .map_err(|err| LedgerError::git("检查提交祖先关系失败", err))
    }

    /// Return the set of commit OID strings along `branch_head`'s first-parent chain back to
    /// `merge_base(main_head, branch_head)` (inclusive).
    pub fn branch_ancestry_oids(
        &self,
        branch_head: gix::ObjectId,
        main_head: gix::ObjectId,
    ) -> Result<HashSet<String>, LedgerError> {
        let mut oids = HashSet::new();
        if branch_head == main_head {
            oids.insert(branch_head.to_string());
            return Ok(oids);
        }
        let repo = self.repo.to_thread_local();
        let base = repo
            .merge_base(main_head, branch_head)
            .map_err(|err| LedgerError::git("计算分支演化链共同祖先失败", err))?
            .ok_or_else(|| {
                LedgerError::MissingMergeBase(format!(
                    "分支 {branch_head} 与 main {main_head} 缺少共同祖先"
                ))
            })?
            .detach();
        let mut cursor = Some(branch_head);
        while let Some(oid) = cursor {
            oids.insert(oid.to_string());
            if oid == base {
                break;
            }
            let commit = repo
                .find_commit(oid)
                .map_err(|err| LedgerError::git("遍历分支演化链提交失败", err))?;
            cursor = commit.parent_ids().next().map(|id| id.detach());
        }
        Ok(oids)
    }
}

/// Isolated `gix::open::Options` preventing user `~/.gitconfig` / env overrides while
/// keeping repo-local `.git/config` active.
pub fn isolated_open_options() -> gix::open::Options {
    gix::open::Options::isolated().config_overrides([
        "init.defaultBranch=main",
        &format!("core.filesRefLockTimeout={DEFAULT_LOCK_TIMEOUT_MS}"),
        &format!("user.name={DEFAULT_ACTOR_NAME}"),
        &format!("user.email={DEFAULT_ACTOR_EMAIL}"),
    ])
}

fn isolated_open_options_for(actor: &ActorIdentity) -> gix::open::Options {
    gix::open::Options::isolated().config_overrides([
        "init.defaultBranch=main".to_string(),
        format!("core.filesRefLockTimeout={DEFAULT_LOCK_TIMEOUT_MS}"),
        format!("user.name={}", actor.name),
        format!("user.email={}", actor.email),
    ])
}

/// Scan `.git/refs/**/*.lock` and `.git/packed-refs.lock` for leftover lock files.
pub fn inspect_stale_locks(git_dir: &Path) -> Vec<StaleLockFile> {
    let mut found = BTreeSet::new();
    let packed_lock = git_dir.join("packed-refs.lock");
    if packed_lock.is_file() {
        found.insert(packed_lock);
    }

    let refs_dir = git_dir.join("refs");
    if refs_dir.is_dir() {
        collect_lock_files_recursive(&refs_dir, &mut found);
    }

    let now = SystemTime::now();
    found
        .into_iter()
        .map(|path| {
            let age_secs = std::fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|mtime| now.duration_since(mtime).ok())
                .map(|d| d.as_secs());
            let guidance = format!(
                "检测到残留锁文件 '{}'{}；若确认无其他 luoyin 或 Git 进程正在访问该账本，请删除该 .lock 文件以解除锁死。",
                path.display(),
                age_secs
                    .map(|s| format!("（已存在 {s}s）"))
                    .unwrap_or_default()
            );
            StaleLockFile {
                path,
                age_secs,
                guidance,
            }
        })
        .collect()
}

fn collect_lock_files_recursive(dir: &Path, out: &mut BTreeSet<PathBuf>) {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_lock_files_recursive(&path, out);
        } else if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".lock"))
        {
            out.insert(path);
        }
    }
}

pub(crate) fn check_main_monotonicity_inner(
    repo: &gix::Repository,
) -> Result<MainMonotonicityStatus, LedgerError> {
    let Some(last_known) = read_last_known_main(repo)? else {
        return Ok(MainMonotonicityStatus::Unchecked);
    };
    let Ok(current_main) = resolve_ref_oid(repo, MAIN_REF_NAME) else {
        return Ok(MainMonotonicityStatus::Unchecked);
    };
    let is_anc = repo.is_ancestor(last_known, current_main).unwrap_or(false);
    if is_anc {
        Ok(MainMonotonicityStatus::Monotonic {
            last_known_main: last_known.to_string(),
            current_main: current_main.to_string(),
        })
    } else {
        Ok(MainMonotonicityStatus::ExternalRewriteDetected {
            last_known_main: last_known.to_string(),
            current_main: current_main.to_string(),
            warning: format!(
                "检测到 main 主账本可能已被外部工具非单调覆写或回退（上次记录 {last_known} 不是当前 {current_main} 的祖先）。"
            ),
        })
    }
}
