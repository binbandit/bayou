# Set up Bayou

Installing Bayou, registering a repository, and editing shell or agent settings all change the user's machine. Do only the parts they asked for.

## Install

Bayou needs macOS 26 or later, Git and a Rust toolchain.

```sh
cargo install --git https://github.com/binbandit/bayou
bayou doctor   # exit 0 if this Mac supports Bayou, 5 if not
```

Run the same install command again to upgrade. If `bayou` is not found afterwards, add `~/.cargo/bin` to `PATH`.

Never use `--force` with a copy built before 29 December 2026. It kills the programs using a workspace, and one built before 27 December (commit `d0f2689`) could also kill programs that had nothing to do with it. `bayou --version` does not tell builds apart. `bayou burn --help` does: a safe build says that `--force` never stops programs. If yours doesn't, ask to upgrade it first.

## Register a repository

`bayou init` copies the host checkout into a base image. Every workspace starts from that copy, so prepare the checkout first:

1. **Be on the base branch, up to date.** The base is made from the host's current `HEAD`. On a feature branch, every workspace would start with that branch's commits.
2. **Look at `git status`.** Edits to tracked files are left out, although the warm command sees them during `init`, so check for lockfile edits. Untracked files are copied, show up in every workspace and block every burn. Exclude them, or ask the user to commit or ignore them. Never delete or stash the user's files to get a clean status.
3. **Install dependencies and build once,** so workspaces start warm. Put ignored files they need, such as `.env`, in place.
4. **Exclude what should not be shared,** using `exclude_seed_paths` below: logs, large output, Python virtualenvs, absolute symlinks, and secrets that agents shouldn't see. This works for untracked and ignored files only. Git puts tracked ones back.
5. **Check for submodules.** `init` refuses a checkout with initialized submodules. Don't deinitialize them without asking.
6. **Check free disk space.** The copy includes ignored files such as `node_modules`. Bayou's Home folder is left out of Time Machine backups.

```sh
bayou init "/path/to/app" --warm-cmd "pnpm install --frozen-lockfile"
```

Leave out `--warm-cmd` if there is nothing to keep up to date. Use `--name` when the folder name is unclear or already registered. If `init` fails, stop and fix that first.

A `warm_cmd` in the config also runs, even without the flag. During `init` the flag wins. During `sync` the config wins, so keep the command in one place.

The warm command runs with `/bin/sh` in the base image during `init` and every `sync` that finds new commits. It should finish on its own, change only ignored files, and not need Git or slot variables, because there is no `.git` there. After a `sync`, any tracked file it changed shows as modified in every new workspace.

Then prove it works, using the name `init` registered:

```sh
bayou --json run -r app setup-check -- git status --short
```

It should list no files and report `"exit_code": 0` and `"burned": true`.

## Configure

Bayou works without configuration. Settings come from these places, and later ones win:

1. `[defaults]` in `~/.config/bayou/config.toml`
2. `.bayou.toml` in the host checkout, with the same keys at the top level
3. `[repos.<name>]` in `~/.config/bayou/config.toml`

`env` merges by variable, and `exclude_seed_paths` adds up across all three. `bayou doctor` prints the config path in use.

Use the global file for personal settings. Add `.bayou.toml` only if the team wants it committed.

```toml
# ~/.config/bayou/config.toml
max_spare_workspaces = 6        # limit across all repositories, top level only (default 4)

[defaults]
port_base = 4000                # port of slot 0 (default 3000)

[repos.app]
warm_cmd = "pnpm install --frozen-lockfile"
exclude_seed_paths = ["coverage", ".venv"]
spare_workspaces = 6            # workspaces prepared ahead of time (default 2)

[repos.app.env]
PORT = "{{port}}"
DATABASE_URL = "postgres://localhost/app_slot_{{slot}}"
```

- **Ports:** `port_base + slot * port_stride`, with a stride of 10. Slots start at 0, are shared by all repositories and are reused after a burn. Anything named after a slot, such as a database, may hold old data. Set `port_base` in `[defaults]`, because different values per repository can give two workspaces the same port. Move it if the user's own server runs on 3000.
- **Spares:** `bayou new` is quickest when it can take one. Match `spare_workspaces` to the number of agents that start together, and raise `max_spare_workspaces` with it. Each uses about 66 MB of memory.
- **Exclusions:** exact paths from the repository root. Patterns such as `*.log` match nothing.
- **Placeholders in `env`:** `{{slot}}`, `{{port}}`, `{{repo}}`, `{{workspace}}`, `{{mount}}`.
- **Other keys:** `base_branch`, `remote`, `image_size`, `max_sync_depth`.
- **Check your spelling.** Unknown keys are ignored without a warning. Confirm variables with `bayou env <key>`, which prints their values, secrets included.

Config changes apply to later commands, except `exclude_seed_paths`, `image_size` and `remote`, which only matter during `init`.

## Claude Code worktrees

These hooks make Claude Code's own worktrees Bayou workspaces. Merge them into the existing `hooks` in `.claude/settings.json`, or in `~/.claude/settings.json` for every project:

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

- The global file affects every repository. Creating a worktree then fails in any that is not registered with Bayou, or uses the registered repository around it.
- Claude Code gets only the path. The agent still has to load `bayou env` for its port and other variables.
- `claude-remove` keeps a workspace that has unsaved work or is in use, prints a warning and still exits `0`. Look for leftovers with `bayou ls`.
- Don't add `--force` to `claude-remove`. It would throw away unsaved work without anyone being asked.

For any other agent, start it with `bayou run <name> -- <agent command>`, or create the workspace first and start the agent in that folder.

## Shell integration

This is for people working in a terminal. It adds `bayou go` and `bayou cd`, and lets `bayou burn` work from inside a workspace. Agents don't need it.

| Shell | File | Line |
| --- | --- | --- |
| zsh | `~/.zshrc` | `eval "$(bayou shell-init zsh)"` |
| bash | `~/.bashrc` | `eval "$(bayou shell-init bash)"` |
| fish | `~/.config/fish/config.fish` | `bayou shell-init fish \| source` |
