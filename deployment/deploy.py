#!/usr/bin/env python3
"""Puts a commit of main live on Fly, or says why it can't go.

    python3 deployment/deploy.py check [COMMIT]    deployable, or what fails; takes no snapshot and deploys nothing
    python3 deployment/deploy.py deploy [COMMIT]   the same, then snapshot, deploy and quick checks

COMMIT is origin/main when left out. When the relay doesn't answer, name the build that ran last:
--running 8c4e05a (RUNBOOK.md, section 2, step 3). Going back to an older build is step 3, not this.

The order is the point: a red check leaves no snapshot behind, and the deploy starts only once the snapshot shows
as created, because the new build changes the store as it starts. The snapshot is taken every time, so that nobody
has to judge whether a commit touches the store. One deploy runs at a time on this Mac; a second one stops at the lock.
"""
import argparse, fcntl, json, os, shutil, subprocess, sys, tempfile, time, urllib.request
from pathlib import Path

APP = "agents-relay"
HEALTH = os.environ.get("RELAY_HEALTH_URL", "https://agents.otel.cc/health")
STATE = Path(os.environ.get("RELAY_DEPLOY_STATE", Path.home() / ".local/state/agents-relay"))
PAUSE = float(os.environ.get("RELAY_DEPLOY_PAUSE", "5"))        # seconds between two looks at Fly or /health
REPO = Path(__file__).resolve().parent.parent
CHECKS = [["cargo", "fmt", "--check"],
          ["cargo", "clippy", "--locked", "--all-targets", "--", "-D", "warnings"],
          ["cargo", "test", "--locked"]]


class Stop(Exception):
    """Why it doesn't go on, in one sentence."""


def out(*command, cwd=REPO):
    done = subprocess.run(command, cwd=cwd, capture_output=True, text=True)
    if done.returncode:
        raise Stop(f"`{' '.join(command)}` failed: {(done.stderr or done.stdout).strip()[-400:]}")
    return done.stdout.strip()


def fly(*args):
    return json.loads(out("fly", *args, "-a", APP, "--json") or "[]")


def health():
    try:
        with urllib.request.urlopen(HEALTH, timeout=10) as answer:
            return answer.read().decode().strip()
    except OSError:
        return ""


def until(look, tries, what):
    for _ in range(tries):
        found = look()
        if found:
            return found
        time.sleep(PAUSE)
    raise Stop(what)


def commit_to_deploy(name, running):
    out("git", "fetch", "-q", "origin", "main")
    commit = out("git", "rev-parse", "--verify", f"{name}^{{commit}}")
    if subprocess.run(["git", "merge-base", "--is-ancestor", commit, "origin/main"], cwd=REPO).returncode:
        raise Stop(f"{commit[:7]} is not on origin/main")
    now = running or health()
    if not now:
        raise Stop("the relay doesn't answer, so name the build that ran last with --running (RUNBOOK.md, section 2, step 3)")
    now = out("git", "rev-parse", "--verify", f"{now}^{{commit}}")
    if commit != now and subprocess.run(["git", "merge-base", "--is-ancestor", now, commit], cwd=REPO).returncode:
        raise Stop(f"{commit[:7]} is older than the running {now[:7]}: a rollback is step 3 of RUNBOOK.md, section 2")
    return commit, now


def volume():
    machines = fly("machine", "list")
    if len(machines) != 1:
        raise Stop(f"{len(machines)} machines, and the store belongs to exactly one")
    mine = [v for v in fly("volumes", "list") if v.get("attached_machine_id") == machines[0]["id"]]
    if len(mine) != 1:
        raise Stop(f"{len(mine)} volumes on the machine, and it has to be one")
    return mine[0]["id"]


def run_checks(tree):
    env = {**os.environ, "CARGO_TARGET_DIR": os.environ.get("CARGO_TARGET_DIR", str(REPO / "target"))}
    for command in CHECKS:
        print("  " + " ".join(command), flush=True)
        done = subprocess.run((["heavy"] if shutil.which("heavy") else []) + command, cwd=tree, env=env,
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        if done.returncode:
            raise Stop(f"`{' '.join(command)}` is red (exit {done.returncode}):\n{done.stdout.strip()[-1500:]}")


def snapshot(vol):
    before = {s["id"] for s in fly("volumes", "snapshots", "list", vol)}
    out("fly", "volumes", "snapshots", "create", vol, "-a", APP)
    new = until(lambda: [s["id"] for s in fly("volumes", "snapshots", "list", vol)
                         if s["id"] not in before and s.get("status") == "created"],
                120, "the snapshot did not show as created, so nothing was deployed")
    return new[0]


def put_live(tree, commit):
    short = out("git", "rev-parse", "--short=7", commit)
    (tree / "deployment/build").write_text(short + "\n")
    image = next(iter(fly("releases", "--image")), {}).get("ImageRef", "<image>")
    back = f"back: fly deploy --image {image} --rollback --ha=false"
    if subprocess.run(["fly", "deploy", str(tree), "--ha=false", "--remote-only"]).returncode:
        raise Stop(f"fly deploy failed; look at `fly status -a {APP}`. {back}")
    until(lambda: health() == short, 36, f"/health does not name {short}. {back}")
    volume()
    return short


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("mode", choices=["check", "deploy"])
    p.add_argument("commit", nargs="?", default="origin/main")
    p.add_argument("--running", default="", help="the build that ran last, when the relay doesn't answer")
    a = p.parse_args()
    STATE.mkdir(parents=True, exist_ok=True)
    lock = open(STATE / "deploy.lock", "a+")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        lock.seek(0)
        print(f"NOT deployable: locked by {lock.read().strip() or 'another run'}")
        return 1
    lock.truncate(0)
    lock.write(f"{a.mode} {a.commit}, process {os.getpid()}, since {time.strftime('%H:%M')}")
    lock.flush()
    box = Path(tempfile.mkdtemp(prefix="relay-deploy-"))
    tree, saved = box / "tree", ""
    try:
        commit, now = commit_to_deploy(a.commit, a.running)
        if commit == now and not a.running:
            print(f"nothing to deploy: {now[:7]} is running")
            return 0
        vol = volume()
        out("git", "worktree", "add", "--detach", str(tree), commit)
        print(f"{now[:7]} is running, {commit[:7]} is next", flush=True)
        run_checks(tree)
        if a.mode == "check":
            print(f"deployable: {commit[:7]}")
            return 0
        print("  snapshot, and the wait until it is there", flush=True)
        saved = snapshot(vol)
        short = put_live(tree, commit)
        print(f"live: {short}, before it {now[:7]}, snapshot {saved}\n"
              f"Now write `{short}` and its Fly release into RUNBOOK.md, section 2, step 3.")
        return 0
    except Stop as why:
        print(f"{'FAILED after the snapshot ' + saved if saved else 'NOT deployable'}: {why}")
        return 1
    finally:
        if tree.exists():
            subprocess.run(["git", "worktree", "remove", "--force", str(tree)], cwd=REPO, capture_output=True)
        shutil.rmtree(box, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
