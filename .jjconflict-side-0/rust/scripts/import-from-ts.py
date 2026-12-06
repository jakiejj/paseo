#!/usr/bin/env python3
"""Import Node Paseo's Claude Code and Codex agents into Paseo RS.

Reads the TS daemon's agent records ($PASEO_HOME/agents/*/*.json, default
~/.paseo), and for each one opens its directory as an RS project and calls
`agent.import` with the provider session id, then copies the title. Both
daemons resume the same session files, so the conversation carries over.

Skipped: archived agents (unless --include-archived), agents TS shows as
running (unless --include-running; stop them in TS first), providers RS cannot
import (only claude and codex), records without a session id, missing dirs.
Re-running is safe: a session an RS agent already has is not listed by
`agent.sessions.list` and is skipped.

Usage:
  rust/scripts/import-from-ts.py --rs-bin /path/to/rs/paseo --dry-run
  rust/scripts/import-from-ts.py --rs-bin /path/to/rs/paseo [--cwd-prefix ~/github/x]

The RS daemon must be running. `paseo` on PATH is often the TS CLI, so pass
the RS binary with --rs-bin or $PASEO_RS_BIN.
"""

import argparse
import glob
import json
import os
import subprocess
import sys

PROVIDERS = {"claude", "codex"}
LIST_LIMIT = 200  # agent.sessions.list maximum


def die(msg):
    print(f"error: {msg}", file=sys.stderr)
    sys.exit(1)


class Rs:
    def __init__(self, bin_path, extra):
        self.cmd = [bin_path, *extra]

    def call(self, method, params):
        out = subprocess.run(
            [*self.cmd, "call", method, json.dumps(params)],
            capture_output=True,
            text=True,
        )
        if out.returncode != 0:
            raise RuntimeError((out.stderr or out.stdout).strip() or f"exit {out.returncode}")
        return json.loads(out.stdout) if out.stdout.strip() else None


def load_ts_agents(home):
    agents = []
    for path in glob.glob(os.path.join(home, "agents", "*", "*.json")):
        try:
            with open(path) as f:
                agents.append(json.load(f))
        except (OSError, json.JSONDecodeError) as e:
            print(f"warn: unreadable {path}: {e}", file=sys.stderr)
    agents.sort(key=lambda a: a.get("lastActivityAt") or a.get("updatedAt") or "")
    return agents


def skip_reason(a, args):
    provider = a.get("provider")
    session = (a.get("persistence") or {}).get("sessionId")
    if a.get("internal"):
        return "internal agent"
    if provider not in PROVIDERS:
        return f"provider {provider} not importable in RS"
    if args.provider and provider != args.provider:
        return "filtered by --provider"
    if not session:
        return "no provider session id"
    if a.get("archivedAt") and not args.include_archived:
        return "archived in TS"
    if a.get("lastStatus") in ("running", "initializing") and not args.include_running:
        return "running in TS (stop it first or --include-running)"
    cwd = a.get("cwd") or ""
    if args.cwd_prefix and not cwd.startswith(args.cwd_prefix):
        return "filtered by --cwd-prefix"
    if not os.path.isdir(cwd):
        return f"directory gone: {cwd}"
    return None


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--rs-bin", default=os.environ.get("PASEO_RS_BIN", "paseo"), help="Paseo RS CLI binary")
    p.add_argument("--ts-home", default=os.environ.get("PASEO_TS_HOME", os.path.expanduser("~/.paseo")))
    p.add_argument("--url", help="RS daemon URL (passed as --url)")
    p.add_argument("--token", help="RS token (passed as --token)")
    p.add_argument("--host", help="RS cluster host to import on (passed as --host)")
    p.add_argument("--provider", choices=sorted(PROVIDERS))
    p.add_argument("--cwd-prefix", type=lambda s: os.path.expanduser(s), help="only agents under this dir")
    p.add_argument("--include-archived", action="store_true", help="import archived agents too (archived in RS)")
    p.add_argument("--include-running", action="store_true")
    p.add_argument("--no-title", action="store_true", help="keep RS's own title")
    p.add_argument("--dry-run", action="store_true", help="print the plan; RS is only read")
    args = p.parse_args()

    extra = []
    for flag in ("url", "token", "host"):
        if getattr(args, flag):
            extra += [f"--{flag}", getattr(args, flag)]
    rs = Rs(args.rs_bin, extra)

    agents = load_ts_agents(args.ts_home)
    if not agents:
        die(f"no agent records under {args.ts_home}/agents")

    todo, rows = [], []
    for a in agents:
        reason = skip_reason(a, args)
        if reason:
            rows.append((a["id"][:8], a.get("provider"), a.get("title") or "", "skip", reason))
        else:
            todo.append(a)

    if todo:
        try:
            rs.call("agent.list", {})
        except Exception as e:
            die(f"{args.rs_bin} is not a reachable Paseo RS CLI/daemon ({e}). Pass --rs-bin, start the RS daemon.")

    workspaces = {}  # cwd -> workspace id
    available = {}  # (workspace, provider) -> set of importable session ids, or None when the list was full
    for a in todo:
        tid, provider, title, cwd = a["id"][:8], a["provider"], a.get("title") or "", a["cwd"]
        session = a["persistence"]["sessionId"]
        try:
            if cwd not in workspaces:
                if args.dry_run:
                    workspaces[cwd] = None
                else:
                    workspaces[cwd] = rs.call("project.open", {"path": cwd})["workspace"]["id"]
            ws = workspaces[cwd]
            key = (cwd, provider)
            if key not in available:
                q = {"provider": provider, "limit": LIST_LIMIT, **({"workspace_id": ws} if ws else {"cwd": cwd})}
                listed = rs.call("agent.sessions.list", q) or []
                ids = {s["session_id"] for s in listed}
                available[key] = None if len(listed) >= LIST_LIMIT else ids
            ids = available[key]
            if ids is not None and session not in ids:
                rows.append((tid, provider, title, "skip", "already in RS, or transcript missing/elsewhere"))
                continue
            if args.dry_run:
                rows.append((tid, provider, title, "would import", cwd))
                continue
            agent = rs.call("agent.import", {"provider": provider, "session_id": session, "workspace_id": ws})
            rid = agent["id"]
            if title and not args.no_title:
                rs.call("agent.rename", {"id": rid, "title": title})
            if a.get("archivedAt"):
                rs.call("agent.archive", {"id": rid})
            rows.append((tid, provider, title, "imported", f"RS {rid}"))
        except Exception as e:
            rows.append((tid, provider, title, "FAILED", str(e).splitlines()[0][:160]))

    w = max((len(r[2][:40]) for r in rows), default=5)
    for tid, provider, title, status, note in rows:
        print(f"{tid}  {provider or '?':7} {title[:40]:{w}}  {status:12} {note}")
    counts = {}
    for r in rows:
        counts[r[3]] = counts.get(r[3], 0) + 1
    print("\n" + ", ".join(f"{k}: {v}" for k, v in sorted(counts.items())))
    sys.exit(1 if counts.get("FAILED") else 0)


if __name__ == "__main__":
    main()
