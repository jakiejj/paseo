# jj fixtures

Real output from jj 0.48.0, run through the script below and read back with jj templates; the push and fetch ops, the `origin` remote entries, the `release` bookmark, the op labels, the agent ids and `doctor.json` are handwritten.

```bash
#!/usr/bin/env bash
# Builds the jj 0.48.0 scenario behind packages/app/src/rust-v2/fixtures/jj/*.json.
# Non-colocated repo (the host's git 2.39 cannot drive colocated jj workspaces).
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
ROOT=/tmp/jjfx-build
rm -rf "$ROOT/repo" "$ROOT/alpha"
mkdir -p "$ROOT/repo"
cd "$ROOT/repo"

jj git init
jj config set --repo user.name Dev
jj config set --repo user.email dev@example.com
# No remote here, so jj's default trunk() would be root(); pin it to the main bookmark.
jj config set --repo 'revset-aliases."trunk()"' 'main'

# 1. Initial commit on main.
printf 'a\nb\nc\n' > app.txt
printf '# Paseo fixture\n' > README.md
jj commit -m "Initial commit"
jj bookmark create main -r @-

# 2. Fix flaky test.
jj new main -m "Fix flaky test"
printf 'a\nB\nc\n' > app.txt
printf 'test("flaky", () => {})\n' > test.txt
jj commit -m "Fix flaky test"

# 3. Update README, then the wip change.
printf 'Appended line.\n' >> README.md
jj describe -m "Update README"
jj new
printf 'wip\n' > wip.txt
WIP=$(jj log --no-graph -r @ -T 'change_id')

# 4. Conflicting trunk change, then rebase the stack onto it.
jj new main -m "Change b to X on trunk"
printf 'a\nX\nc\n' > app.txt
jj bookmark set main -r @
jj edit "$WIP"
jj rebase -b @ -o main

# 5. Second workspace with its own change on trunk.
jj workspace add --no-colocate --name paseo-alpha "$ROOT/alpha"
jj -R "$ROOT/alpha" new main
printf 'alpha\n' > "$ROOT/alpha/alpha.txt"
jj -R "$ROOT/alpha" describe -m "Alpha work"

# Leftover empty change from `jj workspace add` (its initial working copy).
jj abandon 'empty() & mutable() & description(exact:"")'

# 6. Bookmark on Update README.
UPD=$(jj log --no-graph -r 'description(substring:"Update README")' -T 'change_id')
jj bookmark create feature-x -r "$UPD"

# Ops for the log: a bookmark created then reverted, and a restore to an older op and back.
jj bookmark create tmp-scratch -r main
TMP_OP=$(jj op log --no-graph -T 'id ++ " " ++ description ++ "\n"' | grep 'create bookmark tmp-scratch' | head -1 | cut -d' ' -f1)
jj op revert "$TMP_OP"

FIRST_OP=$(jj op log --no-graph -T 'id ++ " " ++ description ++ "\n"' | grep ' commit ' | tail -1 | cut -d' ' -f1)
BEFORE_OP=$(jj op log --no-graph --limit 1 -T 'id')
jj op restore "$FIRST_OP"
jj op restore "$BEFORE_OP"
echo "built $ROOT/repo and $ROOT/alpha"
```
