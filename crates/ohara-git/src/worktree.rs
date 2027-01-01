//! What differs between a checkout and the history it shares.

use anyhow::{Context, Result};
use git2::{Delta, DiffOptions, Patch, Repository, Tree};
use std::path::Path;

/// The repository to walk `checkout`'s history in.
///
/// libgit2 looks for `shallow` in a linked worktree's private git directory
/// and so fails on the cut-off parents; the common directory has the file.
/// Its `HEAD` is the main checkout's, so push the checkout's by id.
pub(crate) fn history_repository(checkout: &Repository) -> Result<Repository> {
    let common = match std::fs::read_to_string(checkout.path().join("commondir")) {
        Ok(relative) => checkout.path().join(relative.trim_end()),
        Err(_) => checkout.path().to_path_buf(),
    };
    Repository::open(common).context("open common git dir")
}

/// For each line of the working-tree `file`, the 1-based number of the same
/// line in `head`, or `None` when the line is not committed. Empty when the
/// file is not in the working tree.
///
/// libgit2 runs the checkout filters (`core.autocrlf`, `.gitattributes`)
/// backwards before comparing, so a CRLF checkout of an untouched file is
/// unchanged. Staged and unstaged edits are both uncommitted.
pub(crate) fn head_lines(
    repo: &Repository,
    head: Option<&Tree<'_>>,
    file: &str,
) -> Result<Vec<Option<u32>>> {
    let workdir = repo.workdir().context("repo has no workdir (bare repo?)")?;
    let Ok(content) = std::fs::read(workdir.join(file)) else {
        return Ok(Vec::new());
    };
    let newlines = content.iter().filter(|&&b| b == b'\n').count();
    let partial = usize::from(content.last().is_some_and(|&b| b != b'\n'));
    let line_count = newlines + partial;

    let Some(head) = head.filter(|tree| tree.get_path(Path::new(file)).is_ok()) else {
        return Ok(vec![None; line_count]);
    };

    let mut options = DiffOptions::new();
    options
        .pathspec(file)
        .disable_pathspec_match(true)
        .context_lines(0)
        .interhunk_lines(0)
        .force_text(true);
    let diff = repo
        .diff_tree_to_workdir(Some(head), Some(&mut options))
        .context("diff HEAD to workdir")?;

    let mut map: Vec<Option<u32>> = Vec::with_capacity(line_count);
    // HEAD line number minus working-tree line number, past the last hunk.
    let mut offset: i64 = 0;
    let unchanged = |map: &mut Vec<Option<u32>>, until: usize, offset: i64| {
        while map.len() < until {
            map.push(u32::try_from(map.len() as i64 + 1 + offset).ok());
        }
    };
    for (index, delta) in diff.deltas().enumerate() {
        if delta.status() != Delta::Modified {
            return Ok(vec![None; line_count]);
        }
        let Some(patch) = Patch::from_diff(&diff, index).context("patch")? else {
            continue;
        };
        for hunk_index in 0..patch.num_hunks() {
            let (hunk, _) = patch.hunk(hunk_index).context("hunk")?;
            // A side with no lines is numbered by the line before the gap.
            let before = |start: u32, lines: u32| start - u32::from(lines > 0);
            let old_before = before(hunk.old_start(), hunk.old_lines());
            let new_before = before(hunk.new_start(), hunk.new_lines());
            unchanged(&mut map, new_before as usize, offset);
            map.resize(map.len() + hunk.new_lines() as usize, None);
            offset =
                i64::from(old_before + hunk.old_lines()) - i64::from(new_before + hunk.new_lines());
        }
    }
    unchanged(&mut map, line_count, offset);
    Ok(map)
}
