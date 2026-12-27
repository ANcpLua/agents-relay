"""deployment/deploy.py against stand-ins for fly, cargo and the relay. No network, nothing is deployed.

    python3 -B -m unittest tests/test_deploy.py
"""
import fcntl, json, os, shutil, subprocess, sys, tempfile, unittest
from pathlib import Path

SCRIPT = Path(os.environ.get("DEPLOY_PY", Path(__file__).resolve().parent.parent / "deployment/deploy.py"))
FAKE = r'''#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
box = Path(os.environ["BOX"]); a = sys.argv[1:]; name = Path(sys.argv[0]).name
def said(k): return (box / k).read_text() if (box / k).exists() else ""
line = " ".join([name] + a)
with open(box / "calls", "a") as f: f.write(line + "\n")
if name == "cargo":
    print("test result: FAILED" if a[0] == said("red") else "ok"); sys.exit(a[0] == said("red"))
if a[:2] == ["machine", "list"]: print(json.dumps([{"id": f"m{n}"} for n in range(int(said("machines") or 1))]))
elif a[:2] == ["volumes", "list"]: print(json.dumps([{"id": "vol1", "attached_machine_id": "m0"}, {"id": "vol2", "attached_machine_id": None}]))
elif a[:3] == ["volumes", "snapshots", "create"]: (box / "ordered").write_text("0"); print("scheduled")
elif a[:3] == ["volumes", "snapshots", "list"]:
    rows = [{"id": "daily", "status": "created"}]
    if said("ordered"):
        looks = int(said("ordered")) + 1; (box / "ordered").write_text(str(looks))
        rows.append({"id": "mine", "status": "created" if looks > 2 and not said("stuck") else "creating"})
    print(json.dumps(rows))
elif a[0] == "releases": print(json.dumps([{"Version": 4, "ImageRef": "registry/old"}, {"Version": 3, "ImageRef": "registry/older"}]))
elif a[0] == "deploy":
    with open(box / "calls", "a") as f: f.write(f"looks at the snapshot before the deploy: {said('ordered')}\n")
    if not said("deaf"): (box / "health").write_text((Path(a[1]) / "deployment/build").read_text())
'''


class Deploy(unittest.TestCase):
    def setUp(self):
        self.box = Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, self.box, True)
        self.repo, tools = self.box / "repo", self.box / "tools"
        tools.mkdir(); (self.repo / "deployment").mkdir(parents=True)
        for name in ("fly", "cargo"):
            (tools / name).write_text(FAKE); (tools / name).chmod(0o755)
        shutil.copy(SCRIPT, self.repo / "deployment/deploy.py")
        self.env = {"PATH": f"{tools}:{Path(sys.executable).parent}:/usr/bin:/bin", "HOME": str(self.box), "BOX": str(self.box),
                    "RELAY_HEALTH_URL": (self.box / "health").as_uri(), "RELAY_DEPLOY_STATE": str(self.box / "state"), "RELAY_DEPLOY_PAUSE": "0",
                    **{f"GIT_{who}_{what}": "t@example.invalid" for who in ("AUTHOR", "COMMITTER") for what in ("NAME", "EMAIL")}}
        self.git("init", "-q", "-b", "main"); self.git("init", "-q", "--bare", str(self.box / "origin"))
        self.git("remote", "add", "origin", str(self.box / "origin"))
        self.old, self.running, self.next = (self.commit(n) for n in ("old", "running", "next"))
        self.git("push", "-q", "origin", "main")
        self.put("health", self.running)

    def git(self, *a):
        return subprocess.run(["git", *a], cwd=self.repo, env=self.env, check=True, capture_output=True, text=True).stdout.strip()

    def commit(self, text):
        (self.repo / "file").write_text(text); self.git("add", "-A"); self.git("commit", "-qm", text)
        return self.git("rev-parse", "--short=7", "HEAD")

    def put(self, name, text="1"):
        (self.box / name).write_text(text)

    def run_it(self, *a):
        done = subprocess.run([sys.executable, "-B", "deployment/deploy.py", *a], cwd=self.repo, env=self.env, capture_output=True, text=True, timeout=50)
        calls = (self.box / "calls").read_text().splitlines() if (self.box / "calls").exists() else []
        self.assertEqual(self.git("worktree", "list").count("\n"), 0, "a worktree was left behind")
        return done.returncode, done.stdout + done.stderr, calls

    def none_of(self, calls, *starts):
        self.assertEqual([c for c in calls if c.startswith(starts)], [])

    def test_the_deploy_comes_after_the_checks_and_after_the_snapshot_is_there(self):
        end, said, calls = self.run_it("deploy")
        self.assertEqual(end, 0, said)
        steps = [c.split(" -a ")[0] for c in calls if c.startswith(("cargo", "fly volumes snapshots create", "fly deploy"))]
        self.assertEqual([s.split()[1] for s in steps], ["fmt", "clippy", "test", "volumes", "deploy"])
        self.assertIn("looks at the snapshot before the deploy: 3", calls)
        self.assertIn(f"live: {self.next}, before it {self.running}, snapshot mine", said)

    def test_check_takes_no_snapshot_and_deploys_nothing(self):
        end, said, calls = self.run_it("check")
        self.assertEqual((end, f"deployable: {self.next}" in said), (0, True), said)
        self.none_of(calls, "fly volumes snapshots create", "fly deploy")

    def test_a_red_check_leaves_no_snapshot(self):
        for red in ("fmt", "clippy", "test"):
            self.put("red", red)
            end, said, calls = self.run_it("deploy")
            self.assertEqual((end, "NOT deployable" in said, f"cargo {red}" in said), (1, True, True), said)
            self.none_of(calls, "fly volumes snapshots create", "fly deploy")

    def test_a_snapshot_that_never_finishes_stops_the_deploy(self):
        self.put("stuck")
        end, said, calls = self.run_it("deploy")
        self.assertEqual((end, "did not show as created" in said), (1, True), said)
        self.none_of(calls, "fly deploy")

    def test_only_a_commit_of_main_that_is_not_older_than_the_running_one(self):
        self.assertIn("a rollback is step 3", self.run_it("deploy", self.old)[1])
        aside = self.commit("not pushed")
        end, said, calls = self.run_it("deploy", aside)
        self.assertEqual((end, "is not on origin/main" in said), (1, True), said)
        self.none_of(calls, "cargo", "fly deploy")

    def test_the_lock_lets_one_run_at_a_time(self):
        (self.box / "state").mkdir()
        with open(self.box / "state/deploy.lock", "w") as held:
            held.write("deploy abc, process 7"); held.flush(); fcntl.flock(held, fcntl.LOCK_EX)
            end, said, calls = self.run_it("deploy")
        self.assertEqual((end, "locked by deploy abc, process 7" in said, calls), (1, True, []), said)
        self.assertEqual(self.run_it("check")[0], 0)

    def test_a_relay_that_stays_with_the_old_build_is_a_failure_with_the_way_back(self):
        self.put("deaf")
        end, said, _ = self.run_it("deploy")
        self.assertEqual((end, "FAILED after the snapshot mine" in said, "--image registry/old --rollback" in said), (1, True, True), said)

    def test_a_relay_that_is_down_needs_the_last_build_by_name(self):
        (self.box / "health").unlink()
        self.assertIn("--running", self.run_it("deploy")[1])
        self.assertEqual(self.run_it("deploy", "--running", self.running)[0], 0)

    def test_a_second_machine_stops_it(self):
        self.put("machines", "2")
        self.assertIn("2 machines", self.run_it("check")[1])

    def test_nothing_to_deploy(self):
        self.put("health", self.next)
        end, said, calls = self.run_it("deploy")
        self.assertEqual((end, "nothing to deploy" in said), (0, True), said)
        self.none_of(calls, "cargo", "fly deploy")


if __name__ == "__main__":
    unittest.main()
