# Maintain Bayou

Start with `bayou doctor` and `bayou ls`. Both are safe to run at any time.

## Keep the base fresh

New workspaces already start from the newest base-branch commit the host has fetched, as long as it builds on the base image's commit. `bayou sync` moves the shared base image itself forward and runs the warm command again, so dependencies match and there is less to check out. Without a warm command, dependencies stay as they were.

Pick the one you need:

- `bayou sync -r app` updates one repository.
- `bayou sync -r app --force-warm` also runs the warm command when there are no new commits.
- `bayou sync --all` updates every registered repository and stops at the first failure.

Sync after dependencies change on the base branch, after its history is rewritten, or when `bayou new` gets slower. It leaves running workspaces alone, and they keep their old base.

A sync never copies files from the host by itself. When an ignored file such as `.env` changes there, let the warm command copy it, then run `bayou sync -r app --force-warm`. Nothing has to be burned:

```toml
# the config file that `bayou doctor` prints
[repos.app]
warm_cmd = "pnpm install --frozen-lockfile && install -m 600 '/path/to/app/.env' .env"
```

First check that the base branch doesn't track the file and that its own `.gitignore` covers it, or it can end up in a commit. Don't copy one that is in `exclude_seed_paths`, because someone kept it out on purpose. If it is excluded later, take the copy step out too. Workspaces that already exist keep their old copy. Update it only in your own, after the same check there.

Only a new `image_size`, `remote` or `exclude_seed_paths` needs the base rebuilt:

1. Note the current settings, because removal erases them. Look in the config, and under `repos.<repo>` in `state.json` in the Home folder that `bayou doctor` prints: `host_path`, `remote_name`, `base_branch`, `warm_cmd`, and `logical_size` inside `generations`. Read that file, never edit it.
2. List the workspaces with `bayou ls -r <repo>`. Burn them one by one, with the agreement of whoever owns each.
3. Run `bayou repos remove <repo>`. It refuses while any workspace is left. Don't add `--force`, which burns them all along with any unsaved work.
4. [Register the repository again](setup.md#register-a-repository) with the same `--name`. Pass the other old values only if they are still right, because during `init` a flag beats the config.

## After a restart

macOS detaches the volumes, but the work is still on disk. `bayou ls` shows these workspaces as `unmounted`.

```sh
bayou resume <key>
```

The path and slot stay the same. Load `bayou env` again and restart any servers.

## Free disk space

```sh
bayou ls            # DELTA is what each workspace has written, not counting layers shared with a fork
bayou gc --dry-run
bayou gc            # removes leftovers in every repository, never a workspace that still has its data
```

Burning finished workspaces frees the most. `bayou gc --prune-unmounted` deletes every unmounted workspace with its unsaved work, and after a restart that can be all of them. Resume and check them instead, unless the user agreed to lose them.

To give back the memory that spares use, set `max_spare_workspaces = 0` in the global config and run `bayou gc`. That turns spares off for every repository.

## Protect the host checkout

Workspaces read Git objects from the host repository. While any exist, don't move or delete the host checkout, run `git gc --prune=now` in it, or delete its `refs/bayou/*`.

## Fix common problems

| Symptom | Cause and fix |
| --- | --- |
| `cannot infer repository` | You are outside the host checkout. Pass `-r <repo>`, using a name from `bayou repos`. |
| `workspace ... already exists` | Another task may own it. Check `bayou ls`, then choose another name. |
| Every new workspace has the same untracked or modified files | They are in the base. Untracked files were in the host during `init`, or the warm command made them. Exclude them or fix the command, then rebuild. Modified tracked files come from the warm command, so fix it and run `bayou sync --force-warm`. |
| `sync` fails in the warm command | The old base stays in use. Bayou shows only the command's stderr, so run it in a new workspace to see everything, then fix it and sync again. If it works there, it probably needs `.git`, which it doesn't get during a sync. |
| Burn refuses over commits that were already published | Bayou only trusts what Git recorded. Run `git fetch <remote>` in the workspace, or fetch the branch in the host, then burn again. |
| Burn refuses over a local tag | Ask whether it should be published. If so, push it, then run `git fetch --tags <remote>` in the host. Don't delete a tag you didn't create. |
| `a fork of workspace ... was interrupted` | The file it names may hold the only copy of some work. The `--force` it suggests deletes that, and `gc --prune-unmounted` can too. Keep the workspace and show the user the message. |
| Busy because of your own shell | It is inside the workspace. Leave it and burn by key. |
| `mount point ... is occupied by a different volume` | Stop and show the user. Don't unmount it for them. |

## Remove Bayou

Only on request, and in this order. Stop if a step refuses.

1. Burn every workspace, with the agreement of whoever owns each.
2. Run `bayou repos remove <repo>` for each repository.
3. Check that `bayou ls` and `bayou repos` are both empty, and note the Home folder from `bayou doctor`.
4. Run `cargo uninstall bayou`, then remove the shell line and Claude Code hooks if they were added.
5. Ask before deleting the Home folder or the config.

## JSON fields and exit codes

- `new`, `fork`, `resume`: `.workspace.mount_point`, `.workspace.id`, `.env.port`. The output includes every `env` value, so keep it out of logs if the config holds secrets.
- `ls`: an array with `.key`, `.mounted`, `.mount_point`, `.git_status` and `.git_error`. `.git_status` is null with `--fast` and when the check failed, so null does not mean clean.
- `run`: `.workspace_key`, `.exit_code`, `.burned`, `.kept_reason`.
- `burn --all`: `.burned` and `.skipped`, each skip with a `.reason`.

| Exit | Meaning |
| --- | --- |
| `1` | Git, disk or other failure, or the name is already taken |
| `2` | Wrong arguments, broken config, or the repository could not be inferred |
| `3` | Unsaved work or unmounted. For `burn --all`, at least one workspace was skipped |
| `4` | No such workspace or repository |
| `5` | This Mac can't run Bayou. `bayou doctor` says why |
| `6` | Workspace in use |

`bayou run` returns the command's own exit code, which can be any of these.
