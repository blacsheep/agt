//! Optional Git worktree isolation for Harness execution sessions.
//!
//! Each session gets its own directory (`<home>/worktrees/<slug>`) and branch
//! (`agt/<slug>`) created from the repository's `HEAD`. Worktrees are never
//! auto-merged, and cleanup refuses to remove directories with uncommitted edits.
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worktree {
    pub repo: PathBuf,
    pub path: PathBuf,
    pub branch: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeStatus {
    pub exists: bool,
    pub dirty: bool,
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .with_context(|| format!("cannot run git {}", args.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        if detail.is_empty() {
            bail!(
                "git {} failed with status {}",
                args.join(" "),
                output.status
            );
        }
        bail!("git {} failed: {detail}", args.join(" "));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn slug(session_id: &str) -> String {
    let mut out = String::with_capacity(16);
    for ch in session_id.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            if out.len() == 16 {
                break;
            }
        }
    }
    if out.is_empty() {
        "session".into()
    } else {
        out
    }
}

/// Resolve the top-level Git repository root and ensure `HEAD` exists.
pub fn verify_repo(repo: &Path) -> Result<PathBuf> {
    let root = git(repo, &["rev-parse", "--show-toplevel"]).context(
        "workspace mode 'worktree' requires working_directory to be inside a Git repository",
    )?;
    git(Path::new(&root), &["rev-parse", "--verify", "HEAD"]).context(
        "workspace mode 'worktree' requires at least one commit (HEAD) in the Git repository",
    )?;
    #[cfg(windows)]
    let root = root.replace('/', "\\");
    Ok(PathBuf::from(root))
}

/// Ensure an isolated Git worktree exists for `session_id` under `<home>/worktrees/`.
pub fn ensure(home: &Path, repo: &Path, session_id: &str) -> Result<Worktree> {
    ensure_with_setup(home, repo, session_id, None)
}

/// Ensure an isolated Git worktree exists and run `setup` once if newly created.
/// Exposes `AGT_WORKTREE_REPO`, `AGT_WORKTREE_PATH`, and `AGT_WORKTREE_BRANCH`.
pub fn ensure_with_setup(
    home: &Path,
    repo: &Path,
    session_id: &str,
    setup: Option<&str>,
) -> Result<Worktree> {
    let root = verify_repo(repo)?;
    let key = slug(session_id);
    let branch = format!("agt/{key}");
    let base = home.join("worktrees");
    std::fs::create_dir_all(&base).context("cannot create worktrees directory")?;
    let path = base.join(&key);

    if path.exists() {
        let ok = git(&path, &["rev-parse", "--is-inside-work-tree"]).is_ok_and(|out| out == "true");
        if !ok {
            bail!(
                "worktree path {} already exists and is not a valid Git worktree",
                path.display()
            );
        }
        return Ok(Worktree {
            repo: root,
            path,
            branch,
        });
    }

    let branch_ref = format!("refs/heads/{branch}");
    let branch_exists = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["show-ref", "--verify", "--quiet", &branch_ref])
        .status()
        .is_ok_and(|s| s.success());
    let path_str = path.to_string_lossy().to_string();
    if branch_exists {
        git(&root, &["worktree", "add", &path_str, &branch])?;
    } else {
        git(
            &root,
            &["worktree", "add", "-b", &branch, &path_str, "HEAD"],
        )?;
    }

    if let Some(script) = setup
        && !script.trim().is_empty()
        && let Err(error) = run_setup(&root, &path, &branch, script)
    {
        // Roll back the freshly created worktree so retrying after fixing setup runs it again.
        let _ = git(&root, &["worktree", "remove", "--force", &path_str]);
        return Err(error);
    }

    Ok(Worktree {
        repo: root,
        path,
        branch,
    })
}

fn run_setup(repo: &Path, path: &Path, branch: &str, script: &str) -> Result<()> {
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new("cmd");
        // /D skips AutoRun; /S /C "..." strips only the outer quotes so inner quotes and %VAR% work.
        cmd.raw_arg(format!("/D /S /C \"{script}\""));
        cmd
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    };
    let output = command
        .current_dir(path)
        .env("AGT_WORKTREE_REPO", repo)
        .env("AGT_WORKTREE_PATH", path)
        .env("AGT_WORKTREE_BRANCH", branch)
        .output()
        .context("cannot run worktree_setup command")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail: String = stderr.trim().chars().take(400).collect();
        if detail.is_empty() {
            bail!("worktree_setup failed with status {}", output.status);
        }
        bail!("worktree_setup failed: {detail}");
    }
    Ok(())
}

/// Check whether a worktree exists on disk and whether it has uncommitted changes.
pub fn status(path: &Path) -> WorktreeStatus {
    if !path.exists() {
        return WorktreeStatus {
            exists: false,
            dirty: false,
        };
    }
    let dirty = git(path, &["status", "--porcelain"])
        .map(|out| !out.is_empty())
        .unwrap_or(true);
    WorktreeStatus {
        exists: true,
        dirty,
    }
}

/// Remove a clean worktree directory while preserving its branch and commits for review.
pub fn remove_if_clean(repo: &Path, path: &Path) -> Result<()> {
    let st = status(path);
    if !st.exists {
        return Ok(());
    }
    if st.dirty {
        bail!(
            "worktree {} has uncommitted changes; commit or discard them before cleanup",
            path.display()
        );
    }
    let path_str = path.to_string_lossy().to_string();
    git(repo, &["worktree", "remove", &path_str])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_repo(dir: &Path) {
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(dir)
                .arg("init")
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["config", "user.email", "t@example.com"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["config", "user.name", "Tester"])
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(dir.join("README.md"), "hello\n").unwrap();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["add", "README.md"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["commit", "-m", "init"])
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn ensure_creates_isolated_worktrees_and_refuses_dirty_cleanup() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());

        let wt1 = ensure(home.path(), repo.path(), "work:alpha-111122223333").unwrap();
        let wt2 = ensure(home.path(), repo.path(), "work:beta-444455556666").unwrap();
        assert_ne!(wt1.path, wt2.path);
        assert_ne!(wt1.branch, wt2.branch);
        assert!(wt1.path.join("README.md").exists());

        // Idempotent re-ensure returns the same worktree.
        let again = ensure(home.path(), repo.path(), "work:alpha-111122223333").unwrap();
        assert_eq!(again.path, wt1.path);
        assert_eq!(again.branch, wt1.branch);

        // Changes in wt1 never leak to wt2 or repo.
        std::fs::write(wt1.path.join("only-wt1.txt"), "x").unwrap();
        assert!(!wt2.path.join("only-wt1.txt").exists());
        assert!(!repo.path().join("only-wt1.txt").exists());
        assert!(status(&wt1.path).dirty);
        assert!(!status(&wt2.path).dirty);

        // Dirty worktree refuses cleanup; clean worktree removes directory.
        assert!(remove_if_clean(&wt1.repo, &wt1.path).is_err());
        assert!(wt1.path.exists());
        remove_if_clean(&wt2.repo, &wt2.path).unwrap();
        assert!(!wt2.path.exists());
    }

    #[test]
    fn non_git_directory_is_rejected() {
        let home = tempfile::tempdir().unwrap();
        let plain = tempfile::tempdir().unwrap();
        assert!(ensure(home.path(), plain.path(), "sess-1").is_err());
    }

    #[test]
    fn setup_runs_once_with_env_and_rolls_back_on_failure() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        std::fs::write(repo.path().join(".env.local"), "TOKEN=demo\n").unwrap();

        #[cfg(windows)]
        let (bad_cmd, ok_cmd, second_cmd) = (
            "echo boom 1>&2 & exit /b 2",
            r#"copy /Y "%AGT_WORKTREE_REPO%\.env.local" .env.local >nul && (echo %AGT_WORKTREE_BRANCH%)> .branch && (echo 1)>> .runs"#,
            "(echo 2)>> .runs",
        );
        #[cfg(not(windows))]
        let (bad_cmd, ok_cmd, second_cmd) = (
            "echo boom >&2; exit 2",
            r#"cp "$AGT_WORKTREE_REPO/.env.local" .env.local && printf '%s\n' "$AGT_WORKTREE_BRANCH" > .branch && echo 1 >> .runs"#,
            "echo 2 >> .runs",
        );

        let bad = ensure_with_setup(home.path(), repo.path(), "setup-bad", Some(bad_cmd));
        assert!(bad.unwrap_err().to_string().contains("boom"));
        assert!(!home.path().join("worktrees/setupbad").exists());

        let wt = ensure_with_setup(home.path(), repo.path(), "setup-ok", Some(ok_cmd)).unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.path.join(".env.local"))
                .unwrap()
                .replace("\r\n", "\n"),
            "TOKEN=demo\n"
        );
        assert_eq!(
            std::fs::read_to_string(wt.path.join(".branch"))
                .unwrap()
                .trim(),
            wt.branch
        );
        // Re-ensuring an existing worktree must not run setup a second time.
        let _ = ensure_with_setup(home.path(), repo.path(), "setup-ok", Some(second_cmd)).unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.path.join(".runs"))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
}
