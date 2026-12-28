---
name: bayou
description: Work in isolated Git workspaces with the Bayou CLI (`bayou`) on macOS. Use when a task needs its own checkout, or several agents work in parallel, in a repository registered with Bayou. Also use when asked to create, fork, push, resume or burn a Bayou workspace, or to install, configure, sync, clean up or troubleshoot Bayou.
---

# Bayou

Bayou gives each task its own checkout of a repository, usually in under a second. Each **workspace** is a copy-on-write disk volume on top of one shared base image, so it starts with dependencies and build caches in place. The user's own checkout is the **host**. Deleting a workspace is a **burn**.

## Check first

```sh
bayou --json repos       # registered repositories and their host paths
bayou --json ls --fast   # every workspace, including other people's and other agents'
```

- Stay in the checkout you were given unless the task calls for a separate one.
- If `bayou` is missing or the repository isn't registered, say so. Follow [references/setup.md](references/setup.md) only if the user asked for setup.
- If you run in a sandbox, request permission for `bayou` commands from the first one. Once a repository is registered, even `repos` and `ls` open a lock file for writing in Bayou's Home folder, and others attach disk images. A sandbox can block both with `Operation not permitted`.

## Do a task in a workspace

Fetch in the host so the workspace starts from the latest base branch, then create it. Skip the fetch if there is no remote:

```sh
git -C "/path/to/app" fetch origin &&   # host path from `bayou repos`
bayou new -r app fix/login              # creates branch fix/login and prints the path
```

Use the repository's own remote where that isn't `origin`, here and in `--ref`.

If `new` fails, stop. A name that is already taken belongs to another task, so choose a different one.

From then on, use its **key**, `<repo>/<id>`, as `bayou ls` shows it. A plain `fix/login` can match a workspace called `login` in a repository called `fix`.

Run every command in the workspace like this, in bash or zsh:

```sh
(
  ws=$(bayou path app/fix-login) &&
  slot_env=$(bayou env app/fix-login) &&
  cd "$ws" && eval "$slot_env" && pnpm test
)
```

Keep both lookups on their own lines. Inside `cd "$(...)"` or `eval "$(...)"` a failed lookup goes unnoticed, and the command runs in the host checkout or with the host's settings. Edit files under the workspace path too, and quote it, because it contains a space by default.

When the work is committed, finish from outside the workspace. Push only if the task includes publishing. It publishes whatever is checked out there, so first check that this is your branch with your commits on it:

```sh
bayou push app/fix-login && bayou burn app/fix-login
```

- **Always give a name.** Without one you get a detached `HEAD` in `ws-N`.
- **Use `new`, not `go` or `cd`.** Those two need shell integration.
- **Starting point:** the newest base-branch commit the host has fetched, without the host's uncommitted edits. If that commit doesn't build on the saved base, because history was rewritten, [sync](references/maintenance.md#keep-the-base-fresh) first. `--ref HEAD` starts from the host's current commit instead.
- **Existing branch:** fetch, then `bayou new -r app feat/x --ref origin/feat/x`. The name alone starts a new branch from the base.
- **Dependencies are usually there already.** Install only if they are missing or don't match the lockfile.
- **Run servers on `$BAYOU_PORT`.** Nothing stops another program from using that port, so check that the server you reach is yours.
- **Run the project's checks yourself.** The host's `.git/hooks` and `core.hooksPath` are not copied.
- **Absolute symlinks and copied Python virtualenvs still point into the host.** Writing through them changes the host, so make a new virtualenv in the workspace.
- **After rewriting your own pushed commits,** add `--force-with-lease` to `bayou push`. Check first that nobody else has pushed to the branch.

## Run one command

```sh
bayou --json run -r app chore/audit -- pnpm test
```

This creates a workspace, runs the command, then burns the workspace if nothing unsaved is left, even when the command failed. Ignored files such as coverage reports go with it. The exit code is the command's own, so `0` does not mean it was burned. Read `burned` and `kept_reason` on stdout. The command's own output goes to stderr. If you get an `error` instead, check `bayou ls` before retrying, because the workspace may still be there.

## Work in parallel

- Create one workspace per agent. Give each agent its key and path, and say who pushes and who burns.
- `bayou fork app/fix-login --name fix/login-b` copies a workspace as it is now, uncommitted edits included. Run it from outside the source, with nothing running in there.
- Starting more than two at once is slower unless [more spares are configured](references/setup.md#configure).

## Burn without losing work

Burn only workspaces you created or were told to remove. `--all` and `--all-repos` reach everyone's, so they need the user's agreement for that whole scope.

A burn deletes ignored files, such as `.env` edits and build output, without asking. Copy out anything you need first.

Exit `3` means the workspace is unmounted, or holds work Bayou can't find anywhere else. The message says which:

| Reason | What to do |
| --- | --- |
| Unpushed commits | Push if the task includes it. Otherwise `bayou burn <key> --save <new-branch>` keeps `HEAD`, and only `HEAD`, as a new branch in the host. |
| Modified or untracked files | Commit the ones that belong to the task. Delete only files you created. If you don't recognize one, keep the workspace. |
| Stash, tag, unfinished rebase, submodule or linked worktree | Resolve it if it is yours. If you can't tell, keep the workspace. |
| Unmounted | `bayou resume <key>`, then look again. |

Exit `6` means something is using the workspace, and the message names it. That includes your own shell if it is inside. Move out, stop the servers you started, and try again. `--force` doesn't change this, because Bayou never stops programs. If something you didn't start is in the way, tell the user. If your agent was started inside the workspace, leave the burn to whoever started it.

Exit `4` means the workspace is already gone. Don't repeat a burn that worked, because someone's new workspace can have the same key by then.

`--force` deletes unsaved work for good. Before using it, show the user what would be lost and get their agreement. Also rule out an [old build](references/setup.md#install), which can kill programs.

Never clean up by hand with `rm -rf`, `diskutil`, `hdiutil` or edits to `state.json`.

When you finish, tell the user which workspaces you kept, and why.

## More

Put `--json` before the subcommand. Errors then arrive on stdout as `{"error": {"kind": "...", "message": "..."}}`.

Read [references/maintenance.md](references/maintenance.md) for JSON fields, exit codes, stale bases, restarts, disk space, removal and troubleshooting.
