<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/logo-light.svg">
    <img alt="bayou logo" src="assets/logo-light.svg" width="104" height="104">
  </picture>
</p>

<h1 align="center">bayou</h1>

<p align="center">
  Fast, O(1) copy-on-write ephemeral Git workspaces for large monorepos and parallel AI coding agents.
</p>

Built on macOS 26+ `diskutil image` (`ASIF` + stacked `--shadow` layers) and isolated `.git` directories sharing `objects/info/alternates`:
- **1 warm base image per repo** (source, `node_modules`, build caches, `.env`)
- **~0.03s to spawn a workspace** when a spare is ready, 0.3-0.5s without, whatever the repo size. Each starts at ~14 MiB
- **~0.12s verified burn** if nothing has written to the workspace and its base image was clean and up to date. After `git status` or edits every file is checked: **0.2s** at 10k files, **0.7-0.8s** at 100k, about **8s** at 1M ([benchmarks](docs/content/docs/benchmarks.mdx))
- **Native kernel APFS + FSEvents speed** (~1.6 GB/s fresh writes, ~1.9 GB/s rewrites, zero FUSE/NFS overhead, zero `sudo`)
- **Zero `git worktree` rot** (isolated `.git/refs` & index per workspace, real local branches without branch-lock conflicts, `refs/bayou/*` GC pins)
- **Zero-downtime `bayou sync`** via stacked shadow layers + fast ASIF compaction
- **Reboot-safe** (`bayou resume` remounts unmounted shadows; `gc` & `burn` never silently drop unsaved work)
- **Drop-in Claude Code hooks** (`WorktreeCreate` / `WorktreeRemove`)

## Quick Start

```bash
# 1. Optional shell integration for `bayou go`, `bayou cd`, and returning to host repo on `bayou burn`
eval "$(bayou shell-init zsh)"

# 2. Register a repo once (seeds from your already-warm checkout, keeping tracked files clean at HEAD)
cd /path/to/monorepo
bayou init --warm-cmd "pnpm install --frozen-lockfile"

# 3. Daily 400-line PR loop
bayou go feat/billing-fix      # Spawns isolated workspace + branch `feat/billing-fix`, exports slot env, cd's in
# ... edit, test, commit ...
bayou push                     # Pushes exact HEAD SHA to origin/feat/billing-fix + prints `gh pr create` command
bayou burn                     # Verifies clean & pushed, ejects shadow, unlinks delta, returns to host repo

# 4. Run an AI agent ephemerally (auto-burns if clean, keeps workspace if unsaved work remains)
bayou run -- claude

# Or work interactively, then burn from inside the shell
bayou run -- zsh

# 5. Checkpoint & fork an active workspace into parallel attempts
bayou fork feat/billing-fix --name feat/billing-alt

# 6. Keep bases fresh across all repos without disturbing active workspaces
bayou sync --all
```

`bayou run -- zsh` (also `bash` or `fish`) loads the shell helper automatically when started from a terminal, or with an explicit `-i` / `--interactive`. The helper uses the executable that started the shell, so local builds work even when `bayou` is missing from `PATH`. Running `bayou burn` returns the shell to the host repo and clears its slot environment. Commands with other shell arguments run as supplied; load `bayou shell-init` yourself for in-place burn in those shells.

## Safety & Burn Guarantees

Before `bayou burn` (or automatic cleanup after `bayou run` / `bayou hook claude-remove`) deletes a workspace, Bayou verifies there are no:
- Staged, unstaged, or untracked non-ignored files
- Git stashes (`refs/stash`)
- Unpublished commits on `HEAD`, local branches, or tags
- Tags you created or changed, including edited annotations
- Open processes holding file handles on the mount

Bayou never stops your programs or unmounts a volume by force. If something is using a workspace, `bayou burn` refuses and names it, even with `--force`. See [programs using a workspace](docs/content/docs/safety.mdx#programs-using-a-workspace).

New workspaces inherit named remotes from the host, so you can run `git pull --rebase upstream main` if the host has an `upstream` remote. Branch fetches skip tags by default. Use `git fetch --tags upstream` when you need them.

Commits and tags that other people published never block a burn, whether they arrived through a pull, a fetched tag, a pull request head, or the host checkout. The same goes for your own work once it is pushed, even if the branch is later rebased, squash-merged or deleted on the remote. When a burn is refused, Bayou names the commits or tags it found. Everything is checked offline; see [how Bayou decides](docs/content/docs/safety.mdx#how-bayou-counts-commits-and-tags).

Files matched by `.gitignore` (such as workspace-local edits to an ignored `.env`, build artifacts, or `node_modules`) are intentionally outside Git tracking and are discarded when a workspace is burned.

Bayou shares the host repository's `.git/objects` store via `objects/info/alternates` and pins every base generation and workspace starting commit (`--ref`) under `refs/bayou/*` so host `git gc` never prunes them. Avoid running `git gc --prune=now` in the host repository immediately after deleting an unrelated host branch if an active workspace manually checked out raw commits from that branch.

## Configuration

Configure defaults or per-repo overrides globally in `~/.config/bayou/config.toml` (no need to commit dotfiles to a work repo), or optionally in `<repo>/.bayou.toml`:

```toml
[defaults]
image_size = "100g"
max_sync_depth = 4
port_base = 3000
port_stride = 10

[defaults.env]
PORT = "{{port}}"

[repos.monorepo]
warm_cmd = "pnpm install --frozen-lockfile"
exclude_seed_paths = [".DS_Store"]

[repos.monorepo.env]
DATABASE_URL = "postgres://localhost/app_slot_{{slot}}"
```

## Agent Skill

This repo includes a skill that teaches coding agents to work in Bayou workspaces, set Bayou up, look after it, and clean up safely. Install it with the `skills` CLI:

```bash
npx skills add binbandit/bayou --skill bayou
```

Add `-g` to use it in every project, or `-a codex` to pick an agent. The files are in [`skills/bayou`](skills/bayou).

## Claude Code Integration

Add to `.claude/settings.json` (or `~/.claude/settings.json`):

```json
{
  "hooks": {
    "WorktreeCreate": [
      { "hooks": [{ "type": "command", "command": "bayou hook claude-create", "timeout": 30 }] }
    ],
    "WorktreeRemove": [
      { "hooks": [{ "type": "command", "command": "bayou hook claude-remove", "timeout": 15 }] }
    ]
  }
}
```
