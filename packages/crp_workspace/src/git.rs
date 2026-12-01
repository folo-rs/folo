// Git access via `git` subprocesses.
//
// The design forbids git2/gix; every read of history, trees, and diffs goes
// through this type. Ref: packages/cargo-release-plan/docs/implementation.md, "Subprocess
// boundaries".

#![allow(
    clippy::self_named_module_files,
    reason = "The subject module owns production code; child modules only organize unit tests."
)]

use std::collections::HashSet;
use std::path::{Component, MAIN_SEPARATOR, Path, PathBuf};
use std::process::Output;
use std::{fs, io, mem};

use ohno::AppError;

use crate::command::{run_capture, run_capture_bytes, run_capture_ok, run_capture_os_bytes, spawn};
use crate::manifest::{PathCase, to_git_separators};
use crate::{
    CommandFailedError, NonUtf8BlobError, NonUtf8PathError, PathTooLongError, ReadFileError,
    UnresolvedRevisionError,
};

mod blob_batch;
pub use blob_batch::decode_blob_batch;
mod blob_reader;
pub use blob_reader::*;
mod observations;
pub use observations::*;
mod live;
pub use live::*;
mod filter_attributes;

#[cfg_attr(coverage_nightly, coverage(off))]
pub mod testing;

/// Name Cargo requires for a manifest.
pub const MANIFEST_FILE_NAME: &str = "Cargo.toml";

/// Pathspec matching manifests below the repository root.
///
/// The `glob` magic makes `**` cross directory boundaries, which the default
/// pathspec syntax does not do.
const MANIFEST_GLOB_PATHSPEC: &str = ":(glob)**/Cargo.toml";

/// Git history must include manifest spellings that the checkout opens as aliases.
const MANIFEST_ICASE_PATHSPECS: [&str; 2] =
    [":(icase,literal)Cargo.toml", ":(icase,glob)**/Cargo.toml"];

/// Tree mode Git records for a symbolic link.
///
/// Ref: the `git ls-tree` documentation, which fixes the set of modes a tree
/// entry may carry.
const SYMLINK_TREE_MODE: &str = "120000";

/// Tree mode Git records for an executable regular file.
///
/// Cargo copies the bit into the archive it builds, so the mode is part of a
/// package's released content rather than a local detail.
/// Ref: packages/cargo-release-plan/docs/design.md, "Released content".
const EXECUTABLE_TREE_MODE: &str = "100755";

/// Tree mode Git records for a regular file without the executable bit.
const REGULAR_TREE_MODE: &str = "100644";

/// The mode Git records for a regular file, chosen by its executable bit.
///
/// Reports name the mode rather than the bit, so that what they print is the
/// vocabulary Git and Cargo both use.
#[must_use]
pub fn tree_mode(executable: bool) -> &'static str {
    if executable {
        EXECUTABLE_TREE_MODE
    } else {
        REGULAR_TREE_MODE
    }
}

/// Remote whose recorded head names the branch releases are made from.
const DEFAULT_REMOTE_HEAD_REF: &str = "refs/remotes/origin/HEAD";

/// Revision used when the remote records no default branch.
///
/// Only reached by a repository that has never recorded a remote head, so the
/// most widely used name for a default branch is the one remaining guess.
const CONVENTIONAL_RELEASE_HISTORY: &str = "origin/main";

/// Where actual release history came from when the caller did not name a revision.
///
/// Which of the two answered decides how much a run should trust the revision,
/// so the distinction is carried to the caller rather than collapsed into a
/// string: a recorded remote head is the repository's own statement of the
/// branch it releases from, while the convention is a guess that a repository
/// releasing from a differently named branch would silently make wrong.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DefaultReleaseHistory {
    /// The remote's recorded default branch.
    RemoteHead(String),
    /// The conventional name, because the remote records no default branch.
    Convention(String),
}

impl DefaultReleaseHistory {
    #[must_use]
    pub fn revision(&self) -> &str {
        match self {
            Self::RemoteHead(revision) | Self::Convention(revision) => revision,
        }
    }
}

/// Interprets what the recorded remote head lookup answered.
///
/// A repository whose remote head is unset fails the lookup rather than
/// answering emptily, but a configuration that answers with nothing names no
/// branch either, so both reach the convention by the same route.
fn decode_default_release_history(recorded: Option<String>) -> DefaultReleaseHistory {
    let recorded = recorded
        .map(|branch| branch.trim().to_owned())
        .filter(|branch| !branch.is_empty());
    match recorded {
        Some(branch) => DefaultReleaseHistory::RemoteHead(branch),
        None => DefaultReleaseHistory::Convention(CONVENTIONAL_RELEASE_HISTORY.to_owned()),
    }
}

/// The tool's access to one Git repository.
///
/// Every historical fact a verdict rests on — the commits on the release-history
/// first-parent line, the manifests and file contents at a commit, the tracked
/// state of the work tree — is read through this type by spawning `git`, so it
/// is the single place where repository state enters classification
/// (packages/cargo-release-plan/docs/implementation.md, "Subprocess boundaries").
///
/// It also owns the translation between the two path spaces the tool works in:
/// commands run at the repository root, while packages are addressed relative
/// to it, so `prefix` records where the invoked workspace sits inside the
/// repository and every query is expressed in repository-relative Git paths.
#[derive(Clone, Debug)]
pub struct GitRepo {
    pub root: PathBuf,
    pub prefix: String,
}

impl GitRepo {
    /// Discovers the repository containing `start` using `git rev-parse`.
    pub fn discover(start: &Path) -> Result<Self, AppError> {
        let dir = if start.is_file() {
            start.parent().unwrap_or(start)
        } else {
            start
        };
        // Both answers are asked of the same directory rather than derived from
        // one another: stripping the root from a path Cargo reported would
        // compare two spellings of the same directory that need not match, since
        // Windows hands out 8.3 short names for some paths and substituted roots can differ.
        //
        // Each answer is read from its own invocation because `git` separates
        // them with a newline, which is a legal character in a path name and so
        // cannot be told apart from one inside an answer.
        let root = run_capture_bytes("git", &["rev-parse", "--show-toplevel"], dir)?;
        // Empty when the repository root is the directory itself.
        let prefix = run_capture_bytes("git", &["rev-parse", "--show-prefix"], dir)?;
        let prefix = strip_terminator(path_text(&prefix)?);
        Ok(Self {
            root: PathBuf::from(strip_terminator(path_text(&root)?)),
            prefix: prefix.strip_suffix('/').unwrap_or(prefix).to_string(),
        })
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The repository-relative directory the repository was discovered from.
    ///
    /// Empty when that directory is the repository root.
    #[must_use]
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    // Native query only; resolved_revision tests output normalization and failure contextualization.
    #[cfg_attr(test, mutants::skip)]
    pub fn rev_parse(&self, rev: &str) -> Result<String, AppError> {
        resolved_revision(
            rev,
            run_capture(
                "git",
                &["rev-parse", "--verify", "--end-of-options", rev],
                &self.root,
            )
            .map_err(Into::into),
        )
    }

    /// Whether one resolved commit is an ancestor of another, including equality.
    // Native Git acquisition; ancestry_outcome interprets statuses in process.
    #[cfg_attr(test, mutants::skip)]
    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool, AppError> {
        let output = spawn(
            "git",
            ["merge-base", "--is-ancestor", ancestor, descendant],
            &self.root,
        )?;
        ancestry_outcome(&output)
    }

    /// The branch releases are made from, used when the caller names no release history.
    ///
    /// `git clone` records the remote's default branch, and `git remote
    /// set-head` refreshes it, so the repository already knows the branch it
    /// releases from and the tool does not have to assume what it is called.
    pub fn default_release_history(&self) -> Result<DefaultReleaseHistory, AppError> {
        let recorded = run_capture_ok(
            "git",
            &["symbolic-ref", "--short", DEFAULT_REMOTE_HEAD_REF],
            &self.root,
        )?;
        Ok(decode_default_release_history(recorded))
    }

    // HEAD is only used as a report label; tests do not pin the exact SHA string.
    #[cfg_attr(test, mutants::skip)]
    pub fn head(&self) -> Result<String, AppError> {
        Ok(run_capture("git", &["rev-parse", "HEAD"], &self.root)?
            .trim()
            .to_string())
    }

    /// First-parent commits reachable from `rev`, newest first, as full hashes.
    // Git owns traversal; revision_lines interprets the acquired output in unit tests.
    #[cfg_attr(test, mutants::skip)]
    pub fn first_parent_commits(&self, rev: &str) -> Result<Vec<String>, AppError> {
        let stdout = run_capture("git", &["rev-list", "--first-parent", rev], &self.root)?;
        Ok(revision_lines(&stdout))
    }

    /// Whether `commit` has a parent that the walk must not treat as a true root.
    ///
    /// A true root commit has no `parent` header. A shallow-boundary commit has
    /// one even though Git cannot resolve `commit^`, and reports `true` here so
    /// the caller reports truncated history instead of a root.
    // Acquires native history observations; parent_boundary retains the lazy decision protocol.
    #[cfg_attr(test, mutants::skip)]
    pub fn has_parent_or_is_shallow_boundary(&self, commit: &str) -> Result<bool, AppError> {
        self.parent_boundary_with_header(commit, self.commit_has_parent_header(commit)?)
    }

    /// Rechecks parent availability and shallow state around a previously acquired raw header.
    #[cfg_attr(test, mutants::skip)] // Native facts stay fresh; parent_boundary owns pure policy.
    pub fn parent_boundary_with_header(
        &self,
        commit: &str,
        has_parent: bool,
    ) -> Result<bool, AppError> {
        parent_boundary(
            has_parent,
            || {
                let spec = format!("{commit}^");
                Ok(run_capture_ok("git", &["rev-parse", "--verify", &spec], &self.root)?.is_some())
            },
            || self.is_shallow(),
        )
    }

    // The commit bytes come from Git; commit_parent_header tests header/message separation.
    #[cfg_attr(test, mutants::skip)]
    pub fn commit_has_parent_header(&self, commit: &str) -> Result<bool, AppError> {
        // `cat-file -p` prints the `parent` header even when the parent object
        // was not fetched (shallow boundary). `rev-list --parents` omits that
        // parent when it cannot be resolved.
        let stdout = run_capture("git", &["cat-file", "-p", commit], &self.root)?;
        // A blank line terminates the header block and the message follows, so
        // only the headers are inspected: a message body line that happens to
        // start with `parent ` must not make a root commit look parented.
        Ok(commit_parent_header(&stdout))
    }

    /// First-parent commits reachable from `rev` that touch a `Cargo.toml`.
    ///
    /// Version and membership can change only on those commits, so classification
    /// reconstructs historical workspaces from this subset rather than every
    /// first-parent commit.
    // Git selects the first-parent paths; retain_manifest_commits tests endpoint retention.
    #[cfg_attr(test, mutants::skip)]
    pub fn first_parent_manifest_commits(
        &self,
        rev: &str,
        case: PathCase,
    ) -> Result<Vec<String>, AppError> {
        let all = self.first_parent_commits(rev)?;
        let paths = match case {
            PathCase::Sensitive => [MANIFEST_FILE_NAME, MANIFEST_GLOB_PATHSPEC],
            PathCase::Insensitive => MANIFEST_ICASE_PATHSPECS,
        };
        let stdout = run_capture(
            "git",
            &["rev-list", "--first-parent", rev, "--", paths[0], paths[1]],
            &self.root,
        )?;
        Ok(retain_manifest_commits(all, &stdout))
    }

    // Native repository query; shallow_observation tests the answer independently of Git.
    #[cfg_attr(test, mutants::skip)]
    pub fn is_shallow(&self) -> Result<bool, AppError> {
        let stdout = run_capture("git", &["rev-parse", "--is-shallow-repository"], &self.root)?;
        Ok(shallow_observation(&stdout))
    }

    /// Text at `commit:rel_path`, or `None` if the path is absent.
    ///
    /// Callers parse the result as TOML. Replacing invalid bytes would turn
    /// content Cargo could never have parsed into a different, parseable
    /// document and classify a package against text Git does not store, so a
    /// blob that is not valid UTF-8 is reported instead.
    // Acquires a blob before the pure, strict text decoder; boundary tests cover addressing.
    #[cfg_attr(test, mutants::skip)]
    pub fn show_file(&self, commit: &str, rel_path: &str) -> Result<Option<String>, AppError> {
        decode_file(self.show_file_bytes(commit, rel_path)?, commit, rel_path)
    }

    /// Raw bytes at `commit:rel_path`, or `None` if the path is absent.
    // Git lookup is native; optional_git_file distinguishes absence from command failure.
    #[cfg_attr(test, mutants::skip)]
    pub fn show_file_bytes(
        &self,
        commit: &str,
        rel_path: &str,
    ) -> Result<Option<Vec<u8>>, AppError> {
        let spec = format!("{commit}:{rel_path}");
        optional_git_file(run_capture_bytes("git", &["show", &spec], &self.root))
    }

    /// Paths under `pathspec` that Git records in the index.
    ///
    /// A recorded path need not exist in the work tree, because a deletion is
    /// tracked until it is staged. Callers that need work-tree presence check
    /// for it separately, so that a deleted released file is still recognised
    /// as one.
    // Native index query; pathspec construction and lossless split_z parsing have unit coverage.
    #[cfg_attr(test, mutants::skip)]
    pub fn ls_files(&self, pathspec: &str) -> Result<Vec<String>, AppError> {
        let stdout = run_capture_bytes(
            "git",
            &["ls-files", "-z", "--", &dir_pathspec(pathspec)],
            &self.root,
        )?;
        split_z(&stdout)
    }

    /// Tracked entries matching `paths`, using the spelling Git records.
    ///
    /// Files a manifest names from outside its package directory are not
    /// covered by any per-directory listing, so their tracked state is asked
    /// for by path. Matching follows the checkout's case rules because Cargo
    /// opens manifest-declared resources through that checkout. An empty input
    /// answers without invoking Git, because `git ls-files` with no pathspec
    /// lists the whole repository.
    // Native query only; tracked_paths_with tests empty selection and case-aware pathspecs.
    #[cfg_attr(test, mutants::skip)]
    pub fn tracked_paths(&self, paths: &[&str], case: PathCase) -> Result<Vec<String>, AppError> {
        Self::tracked_paths_with(paths, case, |args| {
            run_capture_os_bytes("git", args, &self.root)
        })
    }

    /// Modes under `pathspecs` that affect packaged work-tree content.
    ///
    /// The index supplies the baseline mode. `git diff-files` then overlays
    /// changes that Git observes in the work tree, including an unstaged
    /// executable-bit change when `core.fileMode` is active. With that setting
    /// disabled, as it normally is on Windows, Git reports no mode change and
    /// the index remains the portable fallback.
    /// Ref: packages/cargo-release-plan/docs/implementation.md, "Classification".
    ///
    /// An empty input answers without invoking Git, because `git ls-files` with
    /// no pathspec lists the whole repository.
    // Native queries only; work_tree_modes_with tests admission and both acquired record streams.
    #[cfg_attr(test, mutants::skip)]
    pub fn work_tree_modes(
        &self,
        pathspecs: &[&str],
        case: PathCase,
    ) -> Result<WorkTreeModes, AppError> {
        Self::work_tree_modes_with(pathspecs, case, |args| {
            run_capture_os_bytes("git", args, &self.root)
        })
    }

    /// Overlays current work-tree modes on an index admitted in this unchanged interval.
    ///
    /// The index, configuration and work-tree inputs must remain unchanged since admission.
    #[cfg_attr(test, mutants::skip)] // Native overlay; parsing and precedence have pure tests.
    pub fn work_tree_modes_from_index(
        &self,
        mut modes: WorkTreeModes,
        pathspecs: &[&str],
        case: PathCase,
    ) -> Result<WorkTreeModes, AppError> {
        if pathspecs.is_empty() {
            return Ok(WorkTreeModes::default());
        }
        let diff = Self::scoped_outputs(
            &["diff-files", "--raw", "-z", "--no-renames", "--"],
            pathspecs,
            case,
            |args| run_capture_os_bytes("git", args, &self.root),
        )?;
        overlay_work_tree_modes(&diff, &mut modes)?;
        Ok(modes)
    }

    fn tracked_paths_with(
        paths: &[&str],
        case: PathCase,
        run: impl FnMut(&[&str]) -> Result<Vec<u8>, AppError>,
    ) -> Result<Vec<String>, AppError> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let stdout = Self::scoped_outputs(&["ls-files", "-z", "--"], paths, case, run)?;
        let mut paths = split_z(&stdout)?;
        paths.sort_unstable();
        paths.dedup();
        Ok(paths)
    }

    fn work_tree_modes_with(
        pathspecs: &[&str],
        case: PathCase,
        mut run: impl FnMut(&[&str]) -> Result<Vec<u8>, AppError>,
    ) -> Result<WorkTreeModes, AppError> {
        if pathspecs.is_empty() {
            return Ok(WorkTreeModes::default());
        }
        let index =
            Self::scoped_outputs(&["ls-files", "-s", "-z", "--"], pathspecs, case, &mut run)?;
        work_tree_modes_from_outputs(&index, || {
            Self::scoped_outputs(
                &["diff-files", "--raw", "-z", "--no-renames", "--"],
                pathspecs,
                case,
                run,
            )
        })
    }

    /// Untracked, non-ignored paths under `pathspec`.
    // Advisory-only listing; classification does not fail on untracked files.
    #[cfg_attr(test, mutants::skip)]
    pub fn ls_untracked(&self, pathspec: &str, case: PathCase) -> Result<Vec<String>, AppError> {
        self.untracked_paths(&[pathspec], case)
    }

    /// Untracked paths in a union of literal scopes, without querying unrelated directories.
    #[cfg_attr(test, mutants::skip)] // Native adapter; scoped_outputs owns bounded arguments.
    pub fn untracked_paths(&self, paths: &[&str], case: PathCase) -> Result<Vec<String>, AppError> {
        let stdout = Self::scoped_outputs(
            &["ls-files", "-z", "--others", "--exclude-standard", "--"],
            paths,
            case,
            |args| run_capture_os_bytes("git", args, &self.root),
        )?;
        let mut paths = split_z(&stdout)?;
        paths.sort_unstable();
        paths.dedup();
        Ok(paths)
    }

    /// Tree entries under `pathspecs` at `commit`.
    ///
    /// The mode and object id are kept alongside the path because both answer
    /// questions the path cannot. A link's blob holds its target path, which is
    /// indistinguishable from a regular file's content once read, so the mode is
    /// the only place that distinction survives; and the object id is the
    /// content identity Git itself compares by, which is what a work-tree file
    /// has to be compared against once a filter stands between the two.
    // Native tree query; split_z and TreeEntry::parse retain in-process interpretation coverage.
    #[cfg_attr(test, mutants::skip)]
    pub fn ls_tree(&self, commit: &str, pathspecs: &[&str]) -> Result<Vec<TreeEntry>, AppError> {
        let mut args = vec![
            "ls-tree".to_string(),
            "-r".to_string(),
            "-z".to_string(),
            commit.to_string(),
            "--".to_string(),
        ];
        args.extend(pathspecs.iter().map(|pathspec| dir_pathspec(pathspec)));
        let stdout = run_capture_os_bytes("git", &args, &self.root)?;
        Ok(split_z(&stdout)?
            .iter()
            .filter_map(|record| TreeEntry::parse(record))
            .collect())
    }

    /// Applies a scoped NUL-delimited query without exceeding the native command-line budget.
    fn scoped_outputs(
        prefix: &[&str],
        paths: &[&str],
        case: PathCase,
        mut run: impl FnMut(&[&str]) -> Result<Vec<u8>, AppError>,
    ) -> Result<Vec<u8>, AppError> {
        let paths: Vec<_> = paths
            .iter()
            .map(|path| cased_pathspec(path, case))
            .collect();
        let paths: Vec<_> = paths.iter().map(String::as_str).collect();
        let mut output = Vec::new();
        for batch in command_line_batches(&paths, PATH_ARG_BUDGET)? {
            let args: Vec<_> = prefix.iter().copied().chain(batch).collect();
            output.extend(run(&args)?);
        }
        Ok(output)
    }

    /// Object ids the work-tree files at `rel_paths` would be stored under.
    ///
    /// Git converts content on its way into the object database, so a file on
    /// disk and the blob recording it need not hold the same bytes: an LFS
    /// pointer and a line-ending rule both make the two diverge. Asking Git to
    /// hash the work-tree file applies the same conversion the file would get if
    /// it were staged, which puts both ends of a comparison in one
    /// representation. The converted blobs are retained in Git's object database
    /// so patch rendering can read those exact bytes without running a potentially
    /// stateful clean filter twice. This changes no ref, index entry, or work-tree
    /// path; unreachable blobs remain subject to ordinary Git garbage collection.
    /// Ids come back in the order the paths were given.
    // Git owns clean-filter execution and object writes; batching and revision_lines are pure.
    #[cfg_attr(test, mutants::skip)]
    pub fn hash_objects(&self, rel_paths: &[&str]) -> Result<Vec<String>, AppError> {
        let mut ids = Vec::with_capacity(rel_paths.len());
        for chunk in command_line_batches(rel_paths, PATH_ARG_BUDGET)? {
            // The paths are handed to the child borrowed: they outlive the call
            // and copying them would duplicate every path in the request.
            let args = ["hash-object", "-w", "--"].into_iter().chain(chunk);
            let stdout = run_capture_os_bytes("git", args, &self.root)?;
            ids.extend(revision_lines(&String::from_utf8_lossy(&stdout)));
        }
        Ok(ids)
    }

    /// Reads a work-tree symbolic link without following its target.
    ///
    /// A checkout with `core.symlinks=false` materializes an indexed link as a
    /// regular file containing the target text. The recorded mode tells this
    /// observation to read those bytes as a link instead of relying only on
    /// filesystem metadata.
    #[cfg_attr(test, mutants::skip)] // Native filesystem observation; boundary-tested.
    pub fn work_tree_path(
        &self,
        rel_path: &str,
        recorded_symlink: bool,
    ) -> Result<WorkTreePath, AppError> {
        let path = self.root.join(rel_path);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(WorkTreePath::Missing);
            }
            Err(error) => return Err(ReadFileError::caused_by(&path, error).into()),
        };
        if metadata.file_type().is_symlink() {
            return fs::read_link(&path)
                .map(WorkTreeSymlinkTarget::Native)
                .map(WorkTreePath::Symlink)
                .map_err(|error| ReadFileError::caused_by(path, error).into());
        }
        if recorded_symlink {
            return fs::read(&path)
                .map(WorkTreeSymlinkTarget::Placeholder)
                .map(WorkTreePath::Symlink)
                .map_err(|error| ReadFileError::caused_by(path, error).into());
        }
        if metadata.is_file() {
            Ok(WorkTreePath::Regular)
        } else if metadata.is_dir() {
            Ok(WorkTreePath::Directory)
        } else {
            Ok(WorkTreePath::Other)
        }
    }

    /// Bytes of a blob already present in Git's object database.
    // Trivial native command forwarder; binary blob boundary tests verify lossless output.
    #[cfg_attr(test, mutants::skip)]
    pub fn show_blob_bytes(&self, id: &str) -> Result<Vec<u8>, AppError> {
        run_capture_bytes("git", &["cat-file", "blob", id], &self.root)
    }

    /// Reads recorded blob identities in one subprocess, without interpreting their bytes.
    // Native adapter; blob_batch validates request/response framing independently of Git.
    #[cfg_attr(test, mutants::skip)]
    pub fn show_blob_batch(&self, ids: &[&str]) -> Result<Vec<Vec<u8>>, AppError> {
        blob_batch::read(ids, &self.root)
    }

    /// Sizes of required blob identities, acquired together before bounded content reads.
    #[cfg_attr(test, mutants::skip)] // Native adapter; header admission is covered in process.
    pub fn blob_sizes(&self, ids: &[&str]) -> Result<Vec<usize>, AppError> {
        blob_batch::sizes(ids, &self.root)
    }

    /// Whether effective attributes might select a filter driver for any requested path.
    #[cfg_attr(test, mutants::skip)] // Native adapter; response admission is tested in process.
    pub fn may_have_filter_drivers(&self, paths: &[&str]) -> Result<bool, AppError> {
        filter_attributes::read(paths, &self.root)
    }

    /// Every path at `commit`, used to reconstruct historical package metadata.
    // Native tree query with the separately unit-tested lossless path decoder.
    #[cfg_attr(test, mutants::skip)]
    pub fn ls_tree_paths(&self, commit: &str) -> Result<Vec<String>, AppError> {
        let stdout = run_capture_bytes(
            "git",
            &["ls-tree", "-r", "--name-only", "-z", commit],
            &self.root,
        )?;
        split_z(&stdout)
    }
}

fn resolved_revision(revision: &str, result: Result<String, AppError>) -> Result<String, AppError> {
    result
        .map(|stdout| stdout.trim().to_owned())
        .map_err(|error| UnresolvedRevisionError::caused_by(revision, error).into())
}

fn revision_lines(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn commit_parent_header(stdout: &str) -> bool {
    stdout
        .lines()
        .take_while(|line| !line.is_empty())
        .any(|line| line.starts_with("parent "))
}

fn parent_boundary(
    has_header: bool,
    resolve_parent: impl FnOnce() -> Result<bool, AppError>,
    is_shallow: impl FnOnce() -> Result<bool, AppError>,
) -> Result<bool, AppError> {
    if !has_header {
        return Ok(false);
    }
    if resolve_parent()? {
        return Ok(true);
    }
    is_shallow()
}

fn shallow_observation(stdout: &str) -> bool {
    stdout.trim() == "true"
}

fn retain_manifest_commits(all: Vec<String>, stdout: &str) -> Vec<String> {
    let touching: HashSet<String> = revision_lines(stdout).into_iter().collect();
    // Both endpoints are needed even when no manifest changed, to distinguish creation
    // from truncated history. Ref: packages/cargo-release-plan/docs/implementation.md.
    let newest = all.first().cloned();
    let oldest = all.last().cloned();
    all.into_iter()
        .filter(|commit| {
            touching.contains(commit)
                || newest.as_ref() == Some(commit)
                || oldest.as_ref() == Some(commit)
        })
        .collect()
}

/// Interprets optional manifest bytes without replacing invalid UTF-8.
pub fn decode_file(
    bytes: Option<Vec<u8>>,
    commit: &str,
    path: &str,
) -> Result<Option<String>, AppError> {
    bytes
        .map(|bytes| {
            String::from_utf8(bytes)
                .map_err(|error| NonUtf8BlobError::caused_by(commit, path, error).into())
        })
        .transpose()
}

fn optional_git_file(result: Result<Vec<u8>, AppError>) -> Result<Option<Vec<u8>>, AppError> {
    match result {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) => {
            if error
                .find_source::<CommandFailedError>()
                .is_some_and(|failed| is_absent_git_path(failed.stderr()))
            {
                Ok(None)
            } else {
                Err(error)
            }
        }
    }
}

fn work_tree_modes_from_outputs(
    index: &[u8],
    diff: impl FnOnce() -> Result<Vec<u8>, AppError>,
) -> Result<WorkTreeModes, AppError> {
    let mut modes = WorkTreeModes::from_index(index)?;
    overlay_work_tree_modes(&diff()?, &mut modes)?;
    Ok(modes)
}

/// Strips the single record terminator `git` writes after a value.
///
/// Only the terminator goes: a path may legitimately begin or end with a space,
/// so trimming whitespace would silently rename it.
fn strip_terminator(value: &str) -> &str {
    value.strip_suffix('\n').unwrap_or(value)
}

/// Command-line budget one scoped Git invocation may spend on paths.
///
/// Windows renders a child's arguments into a single command line that
/// `CreateProcessW` caps at 32,767 UTF-16 code units, which is the smallest
/// limit among supported platforms. The remainder of that cap is left for the
/// executable path, the fixed arguments, and separators.
const PATH_ARG_BUDGET: usize = 30_000;

/// Splits `rel_paths` into batches whose rendered command line fits the budget.
///
/// A path count cannot bound a command line, because paths vary in length. Each
/// path is charged its worst-case rendered cost, so an ordinary package still
/// takes one round trip while a deeply nested one is split instead of failing
/// to spawn.
fn command_line_batches<'p>(
    rel_paths: &[&'p str],
    budget: usize,
) -> Result<Vec<Vec<&'p str>>, AppError> {
    let mut batches = Vec::new();
    let mut current: Vec<&'p str> = Vec::new();
    let mut spent = 0_usize;
    for path in rel_paths {
        let cost = rendered_arg_cost(path);
        if cost > budget {
            return Err(PathTooLongError::new(*path).into());
        }
        if spent.saturating_add(cost) > budget && !current.is_empty() {
            batches.push(mem::take(&mut current));
            spent = 0;
        }
        current.push(path);
        spent = spent.saturating_add(cost);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    Ok(batches)
}

/// Worst-case command-line cost of one path argument, in UTF-16 code units.
///
/// Quoting can at most double a path's length (every character escaped) and
/// adds surrounding quotes and a separator, so charging that upper bound keeps
/// the estimate on the safe side of the platform cap without modelling any
/// particular quoting rule.
fn rendered_arg_cost(path: &str) -> usize {
    path.encode_utf16()
        .count()
        .saturating_mul(2)
        .saturating_add(3)
}

/// One file recorded in a commit's tree.
///
/// Classification needs more of a tree record than the path: the mode says
/// whether the entry is a symbolic link, and the object id is the content
/// identity a work-tree file is compared against.
#[derive(Clone, Debug)]
pub struct TreeEntry {
    pub path: String,
    pub id: String,
    pub mode: String,
}

impl TreeEntry {
    /// Reads a `<mode> <type> <object>\t<path>` record, skipping anything else.
    #[must_use]
    pub fn parse(record: &str) -> Option<Self> {
        let (metadata, path) = record.split_once('\t')?;
        let mut fields = metadata.split(' ');
        let mode = fields.next()?;
        let _kind = fields.next()?;
        let id = fields.next()?;
        Some(Self {
            path: path.to_string(),
            id: id.to_string(),
            mode: mode.to_string(),
        })
    }

    /// Whether the entry is a symbolic link, which Git marks by a fixed mode.
    #[must_use]
    pub fn is_symlink(&self) -> bool {
        self.mode == SYMLINK_TREE_MODE
    }

    /// Whether the entry carries the executable bit.
    #[must_use]
    pub fn is_executable(&self) -> bool {
        self.mode == EXECUTABLE_TREE_MODE
    }
}

/// A symbolic-link target observed from the work tree without dereferencing it.
#[derive(Debug, Eq, PartialEq)]
pub enum WorkTreeSymlinkTarget {
    /// Target spelling returned by the native filesystem.
    Native(PathBuf),
    /// Target bytes stored in a regular placeholder checkout.
    Placeholder(Vec<u8>),
}

/// Effective kind of one tracked work-tree path.
#[derive(Debug, Eq, PartialEq)]
pub enum WorkTreePath {
    Missing,
    Regular,
    Directory,
    Symlink(WorkTreeSymlinkTarget),
    Other,
}

/// Cached observation of work-tree parent directories.
#[derive(Debug, Default)]
pub struct WorkTreeAncestors {
    safe: HashSet<PathBuf>,
}

impl WorkTreeAncestors {
    /// Returns the first symbolic-link ancestor without following it.
    // Native non-dereferencing metadata; first_symlink_with owns traversal and cache policy.
    #[cfg_attr(test, mutants::skip)]
    pub fn first_symlink(
        &mut self,
        root: &Path,
        relative: &Path,
    ) -> Result<Option<PathBuf>, AppError> {
        self.first_symlink_with(root, relative, |path| {
            fs::symlink_metadata(path).map(|metadata| AncestorMetadata {
                symlink: metadata.file_type().is_symlink(),
                directory: metadata.is_dir(),
            })
        })
    }

    /// Interprets unfollowed parent observations for one unchanged work-tree operation.
    fn first_symlink_with(
        &mut self,
        root: &Path,
        relative: &Path,
        mut observe: impl FnMut(&Path) -> io::Result<AncestorMetadata>,
    ) -> Result<Option<PathBuf>, AppError> {
        let Some(parent) = relative.parent() else {
            return Ok(None);
        };
        let mut current = PathBuf::new();
        for component in parent.components() {
            let Component::Normal(component) = component else {
                continue;
            };
            current.push(component);
            if self.safe.contains(&current) {
                continue;
            }
            let path = root.join(&current);
            let metadata = match observe(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(ReadFileError::caused_by(path, error).into()),
            };
            if metadata.symlink {
                return Ok(Some(current));
            }
            if !metadata.directory {
                return Ok(None);
            }
            self.safe.insert(current.clone());
        }
        Ok(None)
    }
}

/// Only unfollowed entry kind determines whether an ancestor may be traversed.
struct AncestorMetadata {
    symlink: bool,
    directory: bool,
}

/// Interprets Git's ancestry predicate without confusing a query failure with non-ancestry.
fn ancestry_outcome(output: &Output) -> Result<bool, AppError> {
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(CommandFailedError::new(
            "git merge-base --is-ancestor",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        )
        .into()),
    }
}

/// Work-tree modes that affect released artifacts or their interpretation.
///
/// Executable paths provide the mode Cargo copies into the archive. Symlink
/// paths must be rejected before hashing because `core.symlinks=false` can
/// materialize an indexed link as an ordinary work-tree file.
/// Ref: packages/cargo-release-plan/docs/implementation.md, "Content identity and file modes".
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkTreeModes {
    pub executable: HashSet<String>,
    pub symlinks: HashSet<String>,
}

impl WorkTreeModes {
    /// Extracts artifact-relevant modes from an already acquired staged listing.
    pub fn from_index(index: &[u8]) -> Result<Self, AppError> {
        let mut modes = Self::default();
        for record in index.split(|byte| *byte == 0) {
            if let Some((mode, path)) = staged_path_mode(path_text(record)?) {
                modes.set(path, mode);
            }
        }
        Ok(modes)
    }

    /// Whether Git considers `path` an executable regular file.
    #[must_use]
    pub fn is_executable(&self, path: &str) -> bool {
        self.executable.contains(path)
    }

    /// Whether Git records `path` as a symbolic link.
    #[must_use]
    pub fn is_symlink(&self, path: &str) -> bool {
        self.symlinks.contains(path)
    }

    /// Replaces the artifact-relevant mode for `path`.
    pub fn set(&mut self, path: &str, mode: &str) {
        match mode {
            EXECUTABLE_TREE_MODE => {
                self.symlinks.remove(path);
                self.executable.insert(path.to_string());
            }
            SYMLINK_TREE_MODE => {
                self.executable.remove(path);
                self.symlinks.insert(path.to_string());
            }
            _ => {
                self.executable.remove(path);
                self.symlinks.remove(path);
            }
        }
    }
}

/// Reads a `<mode> <object> <stage>\t<path>` index record.
///
/// The mode is read off the record's own first field rather than matched
/// anywhere in the record, so a path that itself looks like a mode cannot be
/// mistaken for one.
fn staged_path_mode(record: &str) -> Option<(&str, &str)> {
    let (metadata, path) = record.split_once('\t')?;
    let mode = metadata.split(' ').next()?;
    Some((mode, path))
}

/// Applies the work-tree modes from NUL-delimited `git diff-files --raw` records.
fn overlay_work_tree_modes(stdout: &[u8], modes: &mut WorkTreeModes) -> Result<(), AppError> {
    let fields = split_z(stdout)?;
    for [header, path] in fields.as_chunks::<2>().0 {
        let mut metadata = header.split_whitespace();
        _ = metadata.next();
        if let Some(mode) = metadata.next() {
            modes.set(path, mode);
        }
    }
    Ok(())
}

/// Rewrites an operating-system path into the `/`-separated form Git reports.
///
/// Only the platform's own separator is rewritten. A backslash is an ordinary
/// character in a file name on Unix, so rewriting one would name a different
/// file, and paths Git itself reports already use `/` on every platform and are
/// therefore taken verbatim.
#[must_use]
pub fn os_path(path: &Path) -> String {
    to_git_separators(&path.to_string_lossy(), MAIN_SEPARATOR).into_owned()
}

/// Turns a directory into a pathspec Git matches literally.
///
/// Directory names come out of the repository, so a name containing pathspec
/// syntax — a `*`, or a leading `:` Git would read as magic — would otherwise
/// select a sibling package's files or fail to select the package's own,
/// producing a release verdict for content that is not the package's.
/// `:(literal)` turns the whole value back into a plain path.
///
/// The repository root is the empty string in every path this tool computes,
/// but Git rejects an empty pathspec, so the root becomes `.`.
fn dir_pathspec(dir: &str) -> String {
    let dir = if dir.is_empty() { "." } else { dir };
    format!(":(literal){dir}")
}

/// Turns a path into a literal pathspec that follows the checkout's case rules.
///
/// Cargo opens manifest-declared resources through the filesystem, while Git
/// pathspecs are case-sensitive by default even on a case-insensitive checkout.
fn cased_pathspec(path: &str, case: PathCase) -> String {
    let path = if path.is_empty() { "." } else { path };
    match case {
        PathCase::Sensitive => format!(":(literal){path}"),
        PathCase::Insensitive => format!(":(icase,literal){path}"),
    }
}

/// Joins a workspace-relative path onto the workspace's git prefix.
///
/// The result is a pathspec that `git ls-files` and `git show` resolve against
/// the repository root. Parent components allow Cargo members beside a nested
/// workspace root to remain addressable. Both operands are already in Git's
/// `/`-separated space.
#[must_use]
pub fn join_git_rel(prefix: &str, workspace_rel: &str) -> String {
    let mut normalized = Vec::new();
    for component in prefix.split('/').chain(workspace_rel.split('/')) {
        match component {
            "" | "." => {}
            ".." if normalized.last().is_some_and(|previous| *previous != "..") => {
                normalized.pop();
            }
            other => normalized.push(other),
        }
    }
    normalized.join("/")
}

/// Whether Git reported a path as absent from the revision.
///
/// The alternative is an operational failure, which the caller must not mistake
/// for an absent path.
///
/// Git has no machine-readable signal for this, so the wording is matched. That
/// is only sound because [`crate::command`] pins the child locale to `C`; a
/// translated Git would report a routine package creation or deletion as an
/// operational error.
fn is_absent_git_path(stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    stderr.contains("does not exist")
        || stderr.contains("exists on disk, but not in")
        || stderr.contains("did not match")
}

/// Splits NUL-terminated `git` path output into paths.
///
/// With `-z` the NUL already delimits every record, so whitespace inside a field
/// is filename data and must survive. Only the empty field after the final
/// terminator is dropped.
///
/// # Errors
///
/// Returns [`NonUtf8PathError`] if any field is not valid UTF-8.
fn split_z(stdout: &[u8]) -> Result<Vec<String>, AppError> {
    stdout
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| path_text(part).map(ToOwned::to_owned))
        .collect()
}

fn path_text(bytes: &[u8]) -> Result<&str, AppError> {
    str::from_utf8(bytes).map_err(|_ignored| {
        NonUtf8PathError::new(String::from_utf8_lossy(bytes).into_owned()).into()
    })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::io;
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt as _;
    #[cfg(windows)]
    use std::os::windows::process::ExitStatusExt as _;
    use std::process::ExitStatus;

    use super::*;

    #[test]
    fn ancestor_observation_stops_at_the_first_link_and_caches_only_safe_directories() {
        let root = Path::new("root");
        let mut ancestors = WorkTreeAncestors::default();
        let mut observed = Vec::new();
        let link = ancestors
            .first_symlink_with(root, Path::new("safe/link/deeper/file"), |path| {
                observed.push(path.to_owned());
                Ok(AncestorMetadata {
                    symlink: path == root.join("safe/link"),
                    directory: path == root.join("safe"),
                })
            })
            .unwrap();
        assert_eq!(link, Some(PathBuf::from("safe/link")));
        assert_eq!(observed, [root.join("safe"), root.join("safe/link")]);

        let link = ancestors
            .first_symlink_with(root, Path::new("safe/link/file"), |path| {
                assert_eq!(path, root.join("safe/link"));
                Ok(AncestorMetadata {
                    symlink: true,
                    directory: false,
                })
            })
            .unwrap();
        assert_eq!(link, Some(PathBuf::from("safe/link")));
        let mut fresh = WorkTreeAncestors::default();
        let link = fresh
            .first_symlink_with(root, Path::new("safe/link/file"), |path| {
                assert_eq!(path, root.join("safe"));
                Ok(AncestorMetadata {
                    symlink: true,
                    directory: false,
                })
            })
            .unwrap();
        assert_eq!(link, Some(PathBuf::from("safe")));
    }

    #[test]
    fn missing_and_non_directory_ancestors_stop_without_becoming_cached() {
        let root = Path::new("root");
        for missing in [false, true] {
            let mut ancestors = WorkTreeAncestors::default();
            let result = ancestors
                .first_symlink_with(root, Path::new("parent/child/file"), |path| {
                    assert_eq!(path, root.join("parent"));
                    if missing {
                        Err(io::ErrorKind::NotFound.into())
                    } else {
                        Ok(AncestorMetadata {
                            symlink: false,
                            directory: false,
                        })
                    }
                })
                .unwrap();
            assert_eq!(result, None);
            let link = ancestors
                .first_symlink_with(root, Path::new("parent/file"), |_| {
                    Ok(AncestorMetadata {
                        symlink: true,
                        directory: false,
                    })
                })
                .unwrap();
            assert_eq!(link, Some(PathBuf::from("parent")));
        }
    }

    #[test]
    fn ancestor_observation_propagates_errors_and_does_not_observe_the_final_component() {
        let root = Path::new("root");
        let mut ancestors = WorkTreeAncestors::default();
        for relative in ["", "file", "./file"] {
            assert_eq!(
                ancestors
                    .first_symlink_with(root, Path::new(relative), |_| panic!("no parent"))
                    .unwrap(),
                None,
            );
        }
        let mut observed = Vec::new();
        assert_eq!(
            ancestors
                .first_symlink_with(root, Path::new("safe/child/file"), |path| {
                    observed.push(path.to_owned());
                    Ok(AncestorMetadata {
                        symlink: false,
                        directory: true,
                    })
                })
                .unwrap(),
            None,
        );
        assert_eq!(observed, [root.join("safe"), root.join("safe/child")]);
        for kind in [
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::NotADirectory,
        ] {
            let error = ancestors
                .first_symlink_with(root, Path::new("failed/file"), |_| Err(kind.into()))
                .unwrap_err();
            assert!(error.find_source::<ReadFileError>().is_some());
            assert_eq!(error.find_source::<io::Error>().unwrap().kind(), kind);
        }
    }

    #[test]
    fn recorded_paths_reject_lossy_decoding() {
        let error = path_text(b"objects-\xff\n").unwrap_err();
        assert!(error.find_source::<NonUtf8PathError>().is_some());
        assert_eq!(
            path_text("objects-\u{fffd}\n".as_bytes()).unwrap(),
            "objects-\u{fffd}\n"
        );
    }

    #[test]
    fn ancestry_status_distinguishes_both_answers_from_query_failure() {
        for (code, expected) in [(0, Ok(true)), (1, Ok(false)), (128, Err(()))] {
            #[cfg(unix)]
            let status = ExitStatus::from_raw(code << 8);
            #[cfg(windows)]
            let status = ExitStatus::from_raw(code);
            let result = ancestry_outcome(&Output {
                status,
                stdout: Vec::new(),
                stderr: b"  native ancestry failure\n".to_vec(),
            });
            match expected {
                Ok(expected) => assert_eq!(result.unwrap(), expected),
                Err(()) => {
                    let error = result.unwrap_err();
                    let condition = error.find_source::<CommandFailedError>().unwrap();
                    assert_eq!(condition.stderr(), "native ancestry failure");
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn ancestry_query_terminated_by_signal_is_not_a_negative_answer() {
        // POSIX wait status encodes signal termination without an exit code.
        let result = ancestry_outcome(&Output {
            status: ExitStatus::from_raw(15),
            stdout: Vec::new(),
            stderr: Vec::new(),
        });
        assert!(
            result
                .unwrap_err()
                .find_source::<CommandFailedError>()
                .is_some()
        );
    }

    #[test]
    fn acquired_git_queries_do_not_turn_empty_selection_into_all_repository_paths() {
        assert_eq!(
            GitRepo::tracked_paths_with(&[], PathCase::Sensitive, |_| panic!("empty query"))
                .unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            GitRepo::work_tree_modes_with(&[], PathCase::Sensitive, |_| panic!("empty query"))
                .unwrap(),
            WorkTreeModes::default()
        );
        assert_eq!(
            GitRepo::tracked_paths_with(&["resource"], PathCase::Insensitive, |args| {
                assert_eq!(args, ["ls-files", "-z", "--", ":(icase,literal)resource"]);
                Ok(b"recorded resource\0".to_vec())
            })
            .unwrap(),
            ["recorded resource"]
        );
        let mut calls = 0;
        let modes = GitRepo::work_tree_modes_with(&["pkg"], PathCase::Sensitive, |args| {
            calls += 1;
            Ok(match calls {
                1 => {
                    assert_eq!(args, ["ls-files", "-s", "-z", "--", ":(literal)pkg"]);
                    b"100755 abc 0\tscript\0".to_vec()
                }
                2 => {
                    assert_eq!(
                        args,
                        [
                            "diff-files",
                            "--raw",
                            "-z",
                            "--no-renames",
                            "--",
                            ":(literal)pkg"
                        ]
                    );
                    b":100755 100644 old new M\0script\0:100644 120000 old new M\0link\0".to_vec()
                }
                _ => panic!("only index and work-tree observations"),
            })
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert!(!modes.is_executable("script"));
        assert!(modes.is_symlink("link"));
        assert!(
            GitRepo::tracked_paths_with(&["pkg"], PathCase::Sensitive, |_| Err(io::Error::other(
                "index"
            )
            .into()))
            .unwrap_err()
            .find_source::<io::Error>()
            .is_some()
        );
        for fail_at in [1, 2] {
            let mut calls = 0;
            assert!(
                GitRepo::work_tree_modes_with(&["pkg"], PathCase::Sensitive, |_| {
                    calls += 1;
                    if calls == fail_at {
                        Err(io::Error::other("modes").into())
                    } else {
                        Ok(vec![])
                    }
                })
                .unwrap_err()
                .find_source::<io::Error>()
                .is_some()
            );
            assert_eq!(calls, fail_at);
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native-scale argument limit; small command_line_batches tests retain coverage"
    )]
    fn overlapping_tracked_scopes_remain_unique_across_argument_batches() {
        // Worst-case escaping plus pathspec magic lets each scope fit, but not their union.
        let path = "a".repeat(PATH_ARG_BUDGET.div_ceil(4));
        let mut calls = 0;
        let paths = GitRepo::tracked_paths_with(
            &[path.as_str(), path.as_str()],
            PathCase::Sensitive,
            |args| {
                calls += 1;
                assert_eq!(args.len(), 4);
                Ok(b"overlapping/file\0".to_vec())
            },
        )
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(paths, ["overlapping/file"]);
    }

    #[test]
    fn acquired_revision_output_is_normalized_and_failures_keep_their_cause() {
        assert_eq!(
            resolved_revision("main", Ok("  full-hash\n".into())).unwrap(),
            "full-hash"
        );
        let error =
            resolved_revision("missing", Err(io::Error::other("git failure").into())).unwrap_err();
        assert!(error.find_source::<UnresolvedRevisionError>().is_some());
        assert!(error.find_source::<io::Error>().is_some());
    }

    #[test]
    fn repository_prefix_is_not_a_filesystem_observation() {
        let git = GitRepo {
            root: PathBuf::from("unused"),
            prefix: "nested/workspace".to_owned(),
        };
        assert_eq!(git.prefix(), "nested/workspace");
    }

    #[test]
    fn acquired_history_retains_endpoints_and_manifest_changes_in_order() {
        assert_eq!(
            revision_lines(" newest\n\n middle \noldest\n"),
            ["newest", "middle", "oldest"]
        );
        assert_eq!(
            retain_manifest_commits(
                ["newest", "unrelated", "changed", "oldest"]
                    .map(str::to_owned)
                    .into(),
                "changed\nside-branch\n\n",
            ),
            ["newest", "changed", "oldest"]
        );
        assert_eq!(retain_manifest_commits(vec!["only".into()], ""), ["only"]);
        assert_eq!(
            retain_manifest_commits(vec![], "outside"),
            Vec::<String>::new()
        );
        assert!(!commit_parent_header(
            "tree object\n\nparent only-in-message\n"
        ));
        assert!(commit_parent_header(
            "tree object\nparent actual\n\nmessage\n"
        ));
        assert!(shallow_observation(" true\n"));
        assert!(!shallow_observation("false\n"));
    }

    #[test]
    fn parent_observations_distinguish_roots_resolved_parents_and_shallow_boundaries() {
        assert!(
            !parent_boundary(false, || panic!("root has no parent"), || panic!("root")).unwrap()
        );
        assert!(parent_boundary(true, || Ok(true), || panic!("resolved parent")).unwrap());
        for shallow in [false, true] {
            assert_eq!(
                parent_boundary(true, || Ok(false), || Ok(shallow)).unwrap(),
                shallow
            );
        }
        let error = parent_boundary(
            true,
            || Err(io::Error::other("parent query").into()),
            || panic!("failed query"),
        )
        .unwrap_err();
        assert!(error.find_source::<io::Error>().is_some());
        let error = parent_boundary(
            true,
            || Ok(false),
            || Err(io::Error::other("shallow query").into()),
        )
        .unwrap_err();
        assert!(error.find_source::<io::Error>().is_some());
    }

    #[test]
    fn captured_files_preserve_binary_bytes_and_only_missing_paths_are_optional() {
        assert_eq!(
            optional_git_file(Ok(vec![0xff, 0])).unwrap(),
            Some(vec![0xff, 0])
        );
        assert_eq!(decode_file(None, "commit", "path").unwrap(), None);
        assert_eq!(
            decode_file(Some(b"text\n".to_vec()), "commit", "path").unwrap(),
            Some("text\n".into())
        );
        assert!(
            decode_file(Some(vec![0xff]), "commit", "path")
                .unwrap_err()
                .find_source::<NonUtf8BlobError>()
                .is_some()
        );
        #[cfg(unix)]
        let status = ExitStatus::from_raw(1 << 8);
        #[cfg(windows)]
        let status = ExitStatus::from_raw(1);
        for diagnostic in [
            "fatal: path 'file' does not exist in 'commit'",
            "fatal: path 'file' exists on disk, but not in 'commit'",
        ] {
            assert_eq!(
                optional_git_file(Err(
                    CommandFailedError::new("git", status, diagnostic).into()
                ))
                .unwrap(),
                None
            );
        }
        optional_git_file(Err(
            CommandFailedError::new("git", status, "bad object").into()
        ))
        .unwrap_err();
        optional_git_file(Err(io::Error::other("pipe").into())).unwrap_err();
    }

    #[test]
    fn acquired_modes_preserve_index_entries_and_apply_work_tree_overrides() {
        let modes = work_tree_modes_from_outputs(b"100755 abc 0\tplain\0invalid\0", || {
            Ok(b":100644 100755 old new M\0script\0:100755 100644 old new M\0plain\0".to_vec())
        })
        .unwrap();
        assert!(modes.is_executable("script"));
        assert!(!modes.is_executable("plain"));
        assert!(!modes.is_executable("missing"));
        work_tree_modes_from_outputs(b"\xff\0", || panic!("invalid index stops acquisition"))
            .unwrap_err();
        work_tree_modes_from_outputs(b"", || Ok(b"\xff\0".to_vec())).unwrap_err();
    }

    #[test]
    fn a_recorded_remote_head_is_the_default_release_history() {
        assert_eq!(
            decode_default_release_history(Some("origin/trunk".to_owned())),
            DefaultReleaseHistory::RemoteHead("origin/trunk".to_owned())
        );
        assert_eq!(
            decode_default_release_history(Some("origin/main\n".to_owned())),
            DefaultReleaseHistory::RemoteHead("origin/main".to_owned())
        );
    }

    #[test]
    fn an_unrecorded_remote_head_falls_back_to_the_convention() {
        assert_eq!(
            decode_default_release_history(None),
            DefaultReleaseHistory::Convention(CONVENTIONAL_RELEASE_HISTORY.to_owned())
        );
        // An answer that names no branch is as unusable as no answer.
        assert_eq!(
            decode_default_release_history(Some(String::new())),
            DefaultReleaseHistory::Convention(CONVENTIONAL_RELEASE_HISTORY.to_owned())
        );
        assert_eq!(
            decode_default_release_history(Some("  \n".to_owned())),
            DefaultReleaseHistory::Convention(CONVENTIONAL_RELEASE_HISTORY.to_owned())
        );
    }

    #[test]
    fn either_default_release_history_yields_its_revision() {
        assert_eq!(
            DefaultReleaseHistory::RemoteHead("origin/trunk".to_owned()).revision(),
            "origin/trunk"
        );
        assert_eq!(
            DefaultReleaseHistory::Convention("origin/main".to_owned()).revision(),
            "origin/main"
        );
    }

    #[test]
    fn only_the_record_terminator_is_stripped() {
        assert_eq!(strip_terminator("packages/demo\n"), "packages/demo");
        // A path may end in a space, so only the terminator goes.
        assert_eq!(strip_terminator("packages/demo \n"), "packages/demo ");
        // Git omits the terminator on the last record of some outputs.
        assert_eq!(strip_terminator("packages/demo"), "packages/demo");
        // A newline is a legal character in a path, so an inner one stays.
        assert_eq!(strip_terminator("odd\nname\n"), "odd\nname");
    }

    #[test]
    fn absent_git_path_matches_known_stderr() {
        assert!(is_absent_git_path(
            "fatal: path 'x' does not exist in 'abc'"
        ));
        assert!(is_absent_git_path(
            "fatal: path 'x' exists on disk, but not in 'abc'"
        ));
        assert!(is_absent_git_path(
            "fatal: Path 'x' did not match any files"
        ));
        assert!(!is_absent_git_path("fatal: bad object abc"));
    }

    /// Tree records are parsed into mode and object.
    ///
    /// The mode and object id are read off the record's own fields, so a path that itself looks
    /// like a mode cannot be mistaken for one.
    #[test]
    fn tree_records_are_parsed_into_mode_and_object() {
        let link = TreeEntry::parse("120000 blob abc\tpackages/foo/link.txt").unwrap();
        assert!(link.is_symlink());
        assert_eq!(link.path, "packages/foo/link.txt");
        assert_eq!(link.id, "abc");

        let file = TreeEntry::parse("100644 blob def\tpackages/foo/real.txt").unwrap();
        assert!(!file.is_symlink());
        assert_eq!(file.id, "def");

        // A regular file whose mode merely starts with the link mode's digits.
        assert!(
            !TreeEntry::parse("1200001 blob abc\tx")
                .unwrap()
                .is_symlink()
        );
        // Not a record at all: no field separator.
        assert!(TreeEntry::parse("120000 blob abc packages/foo").is_none());
        assert!(TreeEntry::parse("120000 blob\tpackages/foo").is_none());
    }

    /// Tree entries report the executable bit off the mode field.
    #[test]
    fn tree_records_report_the_executable_bit() {
        let script = testing::tree_entry("packages/foo/run.sh", EXECUTABLE_TREE_MODE);
        let record = format!("{} blob {}\t{}", script.mode, script.id, script.path);
        assert!(TreeEntry::parse(&record).unwrap().is_executable());
        let plain = TreeEntry::parse("100644 blob def\tpackages/foo/lib.rs").unwrap();
        assert!(!plain.is_executable());
        // A symbolic link is not a regular file and so is never executable.
        assert!(
            !TreeEntry::parse("120000 blob abc\tpackages/foo/link")
                .unwrap()
                .is_executable()
        );
    }

    /// Index records yield their modes and paths.
    ///
    /// The mode is read off the record's own first field, so a path that itself looks like the
    /// executable mode cannot be mistaken for one.
    #[test]
    fn index_records_yield_modes_and_paths() {
        assert_eq!(
            staged_path_mode("100755 abc 0\tpackages/foo/run.sh"),
            Some(("100755", "packages/foo/run.sh"))
        );
        assert_eq!(
            staged_path_mode("120000 abc 0\tpackages/foo/link"),
            Some(("120000", "packages/foo/link"))
        );
        // The path names the executable mode without carrying it.
        assert_eq!(
            staged_path_mode("100644 abc 0\t100755"),
            Some(("100644", "100755"))
        );
        // Not a record at all: no field separator.
        assert_eq!(staged_path_mode("100755 abc 0 packages/foo"), None);
    }

    #[test]
    fn captured_index_modes_reject_non_utf8_paths_and_empty_scopes_select_nothing() {
        let error = WorkTreeModes::from_index(b"100755 abc 0\tbad-\xff\0").unwrap_err();
        assert!(error.find_source::<NonUtf8PathError>().is_some());
        let modes = WorkTreeModes::from_index(b"100755 abc 0\tpkg/file\0").unwrap();
        let git = testing::unopened(Path::new("unopened"));
        assert_eq!(
            git.work_tree_modes_from_index(modes, &[], PathCase::Sensitive)
                .unwrap(),
            WorkTreeModes::default()
        );
    }

    /// A regular file's mode is chosen by its executable bit.
    #[test]
    fn a_regular_files_mode_is_chosen_by_its_executable_bit() {
        assert_eq!(tree_mode(true), EXECUTABLE_TREE_MODE);
        assert_eq!(tree_mode(false), REGULAR_TREE_MODE);
    }

    /// Work-tree mode records overlay the index without confusing content edits.
    #[test]
    fn work_tree_modes_overlay_index_modes() {
        let mut modes = WorkTreeModes::default();
        modes.set("made-plain.sh", EXECUTABLE_TREE_MODE);
        modes.set("unchanged.sh", EXECUTABLE_TREE_MODE);
        modes.set("made-regular-link", SYMLINK_TREE_MODE);
        modes.set("unchanged-link", SYMLINK_TREE_MODE);
        let records = b":100644 100755 old new M\0made-executable.sh\0\
                        :100755 100644 old new M\0made-plain.sh\0\
                        :120000 100644 old new M\0made-regular-link\0\
                        :100644 120000 old new M\0made-link\0\
                        :100644 100644 old new M\0content-only.sh\0";

        overlay_work_tree_modes(records, &mut modes).unwrap();

        assert_eq!(
            modes.executable,
            HashSet::from(["made-executable.sh".to_string(), "unchanged.sh".to_string(),])
        );
        assert_eq!(
            modes.symlinks,
            HashSet::from(["made-link".to_string(), "unchanged-link".to_string()])
        );
        assert!(modes.is_symlink("made-link"));
        assert!(modes.is_symlink("unchanged-link"));
        assert!(!modes.is_symlink("made-regular-link"));
    }

    /// A malformed mode record cannot invent an executable path.
    #[test]
    fn work_tree_mode_without_modes_is_ignored() {
        let mut modes = WorkTreeModes::default();

        overlay_work_tree_modes(b":\0script.sh\0", &mut modes).unwrap();

        assert_eq!(modes, WorkTreeModes::default());
    }

    /// Os path rewrites only the platform separator.
    ///
    /// A backslash is an ordinary character in a file name on Unix, so only the platform's own
    /// separator may be rewritten when an operating-system path enters Git's path space.
    #[test]
    fn os_path_rewrites_only_the_platform_separator() {
        let native = PathBuf::from("packages").join("foo").join("Cargo.toml");
        assert_eq!(os_path(&native), "packages/foo/Cargo.toml");

        if MAIN_SEPARATOR != '\\' {
            assert_eq!(os_path(Path::new(r"odd\name.rs")), r"odd\name.rs");
        }
    }

    /// Short paths all fit one batch.
    ///
    /// Ordinary packages must still take one subprocess, or every classification would pay for
    /// extra round trips.
    #[test]
    fn short_paths_all_fit_one_batch() {
        let paths = ["a", "b"];
        // Exactly filling the budget also checks that equality does not start a new batch.
        let budget = paths.iter().map(|path| rendered_arg_cost(path)).sum();
        let batches = command_line_batches(&paths, budget).unwrap();
        assert_eq!(batches, vec![paths.to_vec()]);
    }

    /// Batching is bounded by the rendered command line, not by a path count.
    #[test]
    fn long_paths_are_split_across_batches() {
        // A small budget exercises the same batching boundary without long strings under Miri.
        let paths = ["a", "bb", "c"];
        let budget = rendered_arg_cost("bb");
        let batches = command_line_batches(&paths, budget).unwrap();
        assert_eq!(batches, vec![vec!["a"], vec!["bb"], vec!["c"]]);
    }

    #[test]
    fn an_empty_request_produces_no_batches() {
        assert_eq!(
            command_line_batches(&[], PATH_ARG_BUDGET).unwrap(),
            Vec::<Vec<&str>>::new()
        );
    }

    /// A path longer than the budget is rejected.
    ///
    /// A path that cannot fit alone would otherwise loop or fail to spawn with an operating-system
    /// message that names no path.
    #[test]
    fn a_path_longer_than_the_budget_is_rejected() {
        let path = "x";
        let error = command_line_batches(&[path], rendered_arg_cost(path) - 1).unwrap_err();
        assert!(error.find_source::<PathTooLongError>().is_some());
    }

    #[test]
    fn rendered_path_cost_counts_utf16_and_quoting() {
        // The supplementary character occupies a surrogate pair; the quote also needs escaping.
        assert_eq!(rendered_arg_cost("a😀\""), 4 * 2 + 3);
    }

    #[test]
    fn join_git_rel_prefixes_when_workspace_is_nested() {
        assert_eq!(join_git_rel("inner", "packages/foo"), "inner/packages/foo");
        assert_eq!(join_git_rel("inner", "../outside"), "outside");
        assert_eq!(join_git_rel("inner/nested", "../../outside"), "outside");
        assert_eq!(join_git_rel("inner", "../../outside"), "../outside");
        assert_eq!(join_git_rel("", "packages/foo"), "packages/foo");
        assert_eq!(join_git_rel("inner", ""), "inner");
        assert_eq!(join_git_rel("inner", "."), "inner");
        assert_eq!(join_git_rel("inner/", "packages/foo"), "inner/packages/foo");
        assert_eq!(join_git_rel("", ""), "");
        assert_eq!(join_git_rel(".", "packages/foo"), "packages/foo");
    }

    #[test]
    fn split_z_drops_empty_trailing_field() {
        assert_eq!(split_z(b"a\0b\0").unwrap(), vec!["a", "b"]);
        assert_eq!(split_z(b"").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn split_z_preserves_whitespace_inside_paths() {
        // With `-z` these characters are filename data, not record separators.
        assert_eq!(
            split_z(b" leading.rs\0trailing.rs \0mid\nline.rs\0").unwrap(),
            vec![" leading.rs", "trailing.rs ", "mid\nline.rs"]
        );
    }

    #[test]
    fn split_z_rejects_a_path_that_is_not_utf8() {
        // A Unix file name is an arbitrary byte string. Substituting the invalid
        // byte would name a file that is not the one Git reported.
        let error = split_z(b"ok.rs\0bad\xffname.rs\0").unwrap_err();
        assert!(error.find_source::<NonUtf8PathError>().is_some());
    }

    #[test]
    fn dir_pathspec_is_literal_and_names_the_repository_root() {
        assert_eq!(dir_pathspec(""), ":(literal).");
        assert_eq!(dir_pathspec("packages/foo"), ":(literal)packages/foo");
        // Without the magic prefix this would select every sibling package.
        assert_eq!(dir_pathspec("packages/foo*"), ":(literal)packages/foo*");
    }

    #[test]
    fn cased_pathspec_follows_the_checkout_case_rules() {
        assert_eq!(
            cased_pathspec("Packages/README.md", PathCase::Sensitive),
            ":(literal)Packages/README.md"
        );
        assert_eq!(
            cased_pathspec("Packages/README.md", PathCase::Insensitive),
            ":(icase,literal)Packages/README.md"
        );
        assert_eq!(
            cased_pathspec("", PathCase::Insensitive),
            ":(icase,literal)."
        );
    }
}
