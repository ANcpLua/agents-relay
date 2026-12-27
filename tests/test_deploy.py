"""deployment/deploy.py against stand-ins for fly, cargo and the relay. No network, nothing is deployed.

    python3 -B -m unittest tests/test_deploy.py

A file in the box switches a stand-in: `red` names the cargo command that fails, `stuck` a snapshot that never gets done, and so on.
"""
import fcntl, os, re, shutil, signal, subprocess, sys, tempfile, time, unittest
from pathlib import Path

SCRIPT = Path(os.environ.get("DEPLOY_PY", Path(__file__).resolve().parent.parent / "deployment/deploy.py"))
FAKE = r'''#!/usr/bin/env python3
import json, os, subprocess, sys, time
from pathlib import Path
box = Path(os.environ["BOX"]); a = sys.argv[1:]; name = Path(sys.argv[0]).name
def said(k): return (box / k).read_text() if (box / k).exists() else ""
def note(text):
    with open(box / "calls", "a") as f: f.write(text + "\n")
note(" ".join([name] + a))
if name == "cargo":
    note(f"cargo in a tree with {Path('file').read_text()}, building in {os.environ.get('CARGO_TARGET_DIR')}")
    if a[0] == "test" and said("meanwhile"): (box / "health").write_text(said("meanwhile"))
    sys.exit(a[0] == said("red"))
if a[:2] == ["machine", "list"]: print(json.dumps([{"id": f"m{n}"} for n in range(int(said("machines") or 1))]))
elif a[:2] == ["volumes", "list"]:
    print(json.dumps([{"id": "vol2" if said("swapped") and said("deployed") else "vol1", "attached_machine_id": "m0"}, {"id": "vol3", "attached_machine_id": None}]))
elif a[:3] == ["volumes", "snapshots", "create"]: (box / "ordered").write_text("0"); print("scheduled")
elif a[:3] == ["volumes", "snapshots", "list"]:
    rows = [{"id": "daily", "status": "created"}]
    if said("ordered"):
        looks = int(said("ordered")) + 1; (box / "ordered").write_text(str(looks))
        rows.append({"id": "mine", "status": "created" if looks > 2 and not said("stuck") else "waiting"})
    print(json.dumps(rows))
elif a[0] == "releases":
    print(json.dumps([{"Status": "failed", "ImageRef": "registry/broken"}, {"Status": "complete", "ImageRef": "registry/good"}, {"Status": "complete", "ImageRef": "registry/older"}]))
elif a[0] == "deploy":
    note(f"fly gets a tree with {(Path(a[1]) / 'file').read_text()}, after {said('ordered')} looks at the snapshot")
    if said("agent"): subprocess.Popen(["sleep", "8"], close_fds=False, start_new_session=True, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if said("slow"): (box / "deploying").write_text("1"); time.sleep(4)
    if said("refused"): sys.exit(1)
    (box / "deployed").write_text("1")
    if said("offline"): (box / "health").unlink(missing_ok=True)
    elif not said("deaf"): (box / "health").write_text((Path(a[1]) / "deployment/build").read_text())
'''
# The three settings and the origin are set from outside, so that the program itself has no switch that could stay on.
RUN = '''import sys; sys.path.insert(0, "deployment"); from pathlib import Path; import deploy
deploy.HEALTH, deploy.STATE, deploy.PAUSE = {health!r}, Path({state!r}), 0
if {ours}: deploy.ORIGIN = "origin$"
sys.exit(deploy.main())'''


class Deploy(unittest.TestCase):
    def setUp(self):
        self.box = Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, self.box, True)
        self.repo, tools, self.state = self.box / "repo", self.box / "tools", self.box / "state"
        tools.mkdir(); (self.repo / "deployment").mkdir(parents=True)
        for name in ("fly", "cargo"):
            (tools / name).write_text(FAKE); (tools / name).chmod(0o755)
        shutil.copy(SCRIPT, self.repo / "deployment/deploy.py")
        self.env = {"PATH": f"{tools}:{Path(sys.executable).parent}:/usr/bin:/bin", "HOME": str(self.box), "BOX": str(self.box), "CARGO_TARGET_DIR": "/somewhere/else",
                    **{f"GIT_{who}_{what}": "t@example.invalid" for who in ("AUTHOR", "COMMITTER") for what in ("NAME", "EMAIL")}}
        self.git("init", "-q", "-b", "main"); self.git("init", "-q", "--bare", "-b", "main", str(self.box / "origin"))
        self.git("remote", "add", "origin", str(self.box / "origin"))
        self.old, self.running, self.middle, self.next = (self.commit(n) for n in ("old", "running", "middle", "next"))
        self.git("push", "-q", "origin", "main")
        self.put("health", self.running)

    def git(self, *a, at=None):
        return subprocess.run(["git", *a], cwd=at or self.repo, env=self.env, check=True, capture_output=True, text=True).stdout.strip()

    def commit(self, text, at=None):
        ((at or self.repo) / "file").write_text(text); self.git("add", "-A", at=at); self.git("commit", "-qm", text, at=at)
        return self.git("rev-parse", "--short=7", "HEAD", at=at)

    def put(self, name, text="1"):
        (self.box / name).write_text(text)

    def command(self, *a, ours=True):
        run = RUN.format(health=(self.box / "health").as_uri(), state=str(self.state), ours=ours)
        return dict(args=[sys.executable, "-B", "-c", run, *a], cwd=self.repo, env=self.env, text=True)

    def run_it(self, *a, ours=True):
        for trace in ("calls", "ordered", "deployed"):
            (self.box / trace).unlink(missing_ok=True)
        done = subprocess.run(**self.command(*a, ours=ours), capture_output=True, timeout=50)
        self.assertEqual(self.git("worktree", "list").count("\n"), 0, "a worktree was left behind")
        return done.returncode, done.stdout + done.stderr, self.calls()

    def calls(self):
        return (self.box / "calls").read_text().splitlines() if (self.box / "calls").exists() else []

    def stops(self, why, *a, before=("fly deploy", "fly volumes snapshots create"), **k):
        end, said, calls = self.run_it(*(a or ("deploy",)), **k)
        self.assertEqual(end, 1, said); self.assertRegex(said, why)
        self.assertEqual([c for c in calls if c.startswith(before)], [], said)

    def test_the_deploy_comes_after_the_checks_and_after_the_snapshot_is_there(self):
        end, said, calls = self.run_it("deploy")
        self.assertEqual(end, 0, said)
        steps = [c.split()[1] for c in calls if re.match("cargo [ft]|cargo clip|fly volumes snapshots create|fly deploy", c)]
        self.assertEqual(steps, ["fmt", "clippy", "test", "volumes", "deploy"])
        self.assertIn("fly gets a tree with next, after 3 looks at the snapshot", calls)
        self.assertTrue(any(re.match(r"fly deploy \S+ --ha=false --remote-only$", c) for c in calls), calls)
        self.assertIn(f"live: {self.next}, before it {self.running}, snapshot mine", said)

    def test_the_commit_asked_for_is_the_one_checked_and_sent(self):
        end, said, calls = self.run_it("deploy", self.middle)
        self.assertEqual((end, f"live: {self.middle}" in said), (0, True), said)
        trees = [c for c in calls if " tree with " in c]
        self.assertEqual((len(trees), [c for c in trees if "tree with middle," not in c]), (4, []))
        self.assertTrue(all(c.endswith(f"building in {self.state / 'target'}") for c in trees[:3]), trees)

    def test_main_is_fetched_first(self):
        other = self.box / "other"
        self.git("clone", "-q", str(self.box / "origin"), str(other))
        newer = self.commit("newer", at=other); self.git("push", "-q", "origin", "main", at=other)
        self.assertIn(f"live: {newer}", self.run_it("deploy")[1])

    def test_check_takes_no_snapshot_and_deploys_nothing(self):
        end, said, calls = self.run_it("check")
        self.assertEqual((end, f"deployable: {self.next}" in said), (0, True), said)
        self.assertEqual([c for c in calls if c.startswith(("fly deploy", "fly volumes snapshots create"))], [])

    def test_a_red_check_leaves_no_snapshot(self):
        for red in ("fmt", "clippy", "test"):
            self.put("red", red); self.stops(f"NOT deployable: `cargo {red}")

    def test_a_snapshot_that_never_finishes_stops_the_deploy(self):
        self.put("stuck"); self.stops("did not show as created", before=("fly deploy",))

    def test_only_a_commit_of_main_on_github_that_contains_the_running_one(self):
        self.stops("a rollback is step 3", "deploy", self.old)
        self.stops("not on origin/main", "deploy", self.commit("not pushed"))
        self.stops("origin is not the repository on GitHub", ours=False)

    def test_one_run_at_a_time(self):
        self.state.mkdir()
        with open(self.state / "deploy.lock", "w") as held:
            held.write("deploy abc, process 7"); held.flush(); fcntl.flock(held, fcntl.LOCK_EX)
            self.stops("locked by deploy abc, process 7", before=("fly", "cargo"))
        self.assertEqual(self.run_it("check")[0], 0)

    def test_the_lock_stays_shut_while_fly_still_deploys(self):
        self.put("slow")
        first = subprocess.Popen(**self.command("deploy"), stdout=subprocess.DEVNULL)
        while not (self.box / "deploying").exists(): time.sleep(0.02)
        first.send_signal(signal.SIGTERM); first.wait()
        second = subprocess.run(**self.command("deploy"), capture_output=True, timeout=50)
        while not (self.box / "deployed").exists(): time.sleep(0.05)      # the first fly ends before its box goes
        self.assertEqual((second.returncode, "locked by deploy" in second.stdout), (1, True), second.stdout)

    def test_what_fly_leaves_running_does_not_keep_the_lock(self):
        self.put("agent")
        self.assertEqual(self.run_it("deploy")[0], 0)
        self.assertNotIn("locked", self.run_it("check")[1])

    def test_a_deploy_from_elsewhere_meanwhile_stops_this_one(self):
        self.put("meanwhile", "fffffff"); self.stops(f"said {self.running} at the start and says fffffff now", before=("fly deploy",))

    def test_what_went_wrong_after_the_deploy_comes_with_the_way_back(self):
        back = "--image registry/good --rollback"
        for switch, why in (("refused", "fly deploy failed"), ("deaf", f"still names {self.running}"), ("offline", "doesn't answer. Look from another network")):
            self.put("health", self.running); self.put(switch)
            end, said, _ = self.run_it("deploy")
            (self.box / switch).unlink()
            self.assertEqual((end, "FAILED after the snapshot mine" in said, why in said, back in said), (1, True, True, True), said)

    def test_a_relay_that_is_down_needs_the_last_build_by_name_and_one_that_answers_refuses_it(self):
        self.stops("so leave --running out", "deploy", self.old, "--running", self.old)
        (self.box / "health").unlink()
        self.stops("with --running")
        self.assertEqual(self.run_it("deploy", "--running", self.running)[0], 0)

    def test_the_store_stays_the_same_one(self):
        self.put("swapped")
        self.assertIn("another volume than before (vol1)", self.run_it("deploy")[1])
        self.put("health", self.running); self.put("machines", "2"); self.stops("2 machines", "check")

    def test_nothing_to_deploy(self):
        self.put("health", self.next)
        end, said, calls = self.run_it("deploy")
        self.assertEqual((end, "nothing to deploy" in said, [c for c in calls if c.startswith("cargo")]), (0, True, []), said)


if __name__ == "__main__":
    unittest.main()
