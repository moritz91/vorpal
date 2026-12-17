#!/usr/bin/env python3
"""Power cuts against a real file system: does an index survive one at any moment?

  powercut.py --image IMG --vorpal BIN points [--every N] [--control 1|2]
  powercut.py --image IMG --vorpal BIN kills N [--seed S]

`points` builds, warms, edits and seeds indexes in a disposable VM on an ext4 that writes nothing
by itself. At each fsync and around each rename of the process (shim.c) the disk is frozen
without flushing (a device-mapper snapshot) and checked as a power cut there would leave it:
CURRENT names the last acknowledged generation or the next one; every file of it is
byte-identical to an undisturbed build; a search finds that state's newest definition; and the
next index and warm end at exactly an undisturbed index. The two controls drop syncs and must
fail, or the test proves nothing. `kills` kills the whole VM at random moments of an endless
edit-index-warm loop, reboots it and checks the same.

IMG: an Ubuntu x86-64 cloud image, opened read-only. Needs qemu, cloud-localds, ssh, gcc, KVM.
Data the disk itself holds in a volatile cache is out of scope: a killed VM keeps what it had
handed to the disk.
"""
import argparse, json, os, queue, random, re, shlex, shutil, signal, socket, subprocess, sys, tempfile, threading, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
OLD_INTERPRETER = b"/lib64/ld-linux-x86-64.so.2\0"


def run(*cmd, **k):
    return subprocess.run([str(c) for c in cmd], check=True, capture_output=True, text=True, **k)


class VM:
    def __init__(self, image, work):
        self.work, self.proc, self.acks = work, None, queue.Queue()
        key = work / "key"
        run("ssh-keygen", "-q", "-t", "ed25519", "-f", key, "-N", "")
        (work / "user-data").write_text("#cloud-config\nusers:\n  - name: pc\n    shell: /bin/bash\n    sudo: ALL=(ALL) NOPASSWD:ALL\n"
                                        f"    ssh_authorized_keys:\n      - {(work / 'key.pub').read_text()}")
        (work / "meta-data").write_text("instance-id: powercut\nlocal-hostname: powercut\n")
        run("cloud-localds", work / "seed.iso", work / "user-data", work / "meta-data")
        fmt = json.loads(run("qemu-img", "info", "--output=json", image).stdout)["format"]
        run("qemu-img", "create", "-f", "qcow2", "-F", fmt, "-b", image.resolve(), work / "root.qcow2")
        run("qemu-img", "create", "-f", "raw", work / "data.raw", "3G")
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        self.ssh = ["ssh", "-p", str(self.port), "-i", str(key), "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=no",
                    "-o", "UserKnownHostsFile=/dev/null", "-o", "LogLevel=ERROR", "-o", "ConnectTimeout=3", "pc@127.0.0.1"]

    def start(self):
        serial = self.work / "serial"
        serial.unlink(missing_ok=True)
        self.proc = subprocess.Popen(
            ["qemu-system-x86_64", "-machine", "q35", "-accel", "kvm", "-m", "8192", "-smp", "8", "-display", "none", "-monitor", "none",
             "-drive", f"file={self.work}/root.qcow2,if=virtio,format=qcow2,cache=none",
             "-drive", f"file={self.work}/data.raw,if=virtio,format=raw,cache=none",
             "-drive", f"file={self.work}/seed.iso,media=cdrom,readonly=on",
             "-nic", f"user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:{self.port}-:22", "-serial", f"unix:{serial},server=on,wait=off"],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        while not serial.exists():
            time.sleep(0.1)
        line = socket.socket(socket.AF_UNIX)
        line.connect(str(serial))
        threading.Thread(target=self._listen, args=(line,), daemon=True).start()
        for _ in range(120):
            try:
                if subprocess.run([*self.ssh, "true"], capture_output=True, timeout=10).returncode == 0:
                    return
            except subprocess.TimeoutExpired:
                pass
            time.sleep(1)
        raise SystemExit("the VM doesn't answer")

    def _listen(self, line):
        for text in line.makefile("r", errors="replace"):
            if found := re.search(r"ACK:(\w+)", text):
                self.acks.put(found[1])

    def root(self, script, **k):
        return subprocess.run([*self.ssh, "sudo bash -c " + shlex.quote(script)], capture_output=True, text=True, **k)

    def cut(self):
        if self.proc:
            self.proc.send_signal(signal.SIGKILL)
            self.proc.wait()
            self.proc = None


def payload(vorpal, work):
    """Everything the guest needs: the binary with the host's C library (the image's may be older)."""
    pc = work / "pc"
    shutil.copytree(HERE / "guest", pc)
    (pc / "lib").mkdir()
    for name in ("libstdc++.so.6", "libgcc_s.so.1", "libm.so.6", "libc.so.6"):
        shutil.copy(f"/usr/lib/x86_64-linux-gnu/{name}", pc / "lib")
    shutil.copy("/lib64/ld-linux-x86-64.so.2", pc / "ld.so")
    code = bytearray(vorpal.read_bytes())
    at = code.find(OLD_INTERPRETER)
    code[at:at + len(OLD_INTERPRETER)] = b"/pc/ld.so".ljust(len(OLD_INTERPRETER), b"\0")
    (pc / "vorpal").write_bytes(code)
    run("gcc", "-O2", "-shared", "-fPIC", "-o", pc / "shim.so", HERE / "shim.c", "-ldl", "-lpthread")
    crates = HERE.parent.parent / "crates"
    (pc / "src").mkdir()
    for file in [*(crates / "resolve/src").glob("*.rs"), *(crates / "kg/src" / f"{n}.rs" for n in ("identity", "communities", "scc", "model"))]:
        shutil.copy(file, pc / "src")
    for file in [pc / "vorpal", pc / "ld.so", *pc.glob("*.sh")]:
        file.chmod(0o755)
    return pc


def points(vm, a):
    env = f"EVERY={a.every}" + (f" CONTROL={a.control}" if a.control else "")
    done = vm.root(f"{env} /pc/run.sh")
    print(done.stdout, done.stderr[-2000:])
    log = vm.root("cat /run/pc/log").stdout.splitlines()
    bad = [line for line in log if "| OK" not in line]
    print(f"{len(log)} power cuts, {len(bad)} with damage")
    if a.control:
        return 0 if bad else "the control shows no damage: this test proves nothing"
    print("\n".join(bad[:20]))
    return 0 if log and not bad else 1


def kills(vm, a):
    rng, state, good = random.Random(a.seed), 0, 0
    done = vm.root("/pc/loop.sh setup")
    if done.returncode:
        return done.stderr
    for i in range(a.count):
        vm.acks = queue.Queue()
        work = subprocess.Popen([*vm.ssh, f"sudo /pc/loop.sh work {state}"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(rng.uniform(1, 6))
        vm.cut()
        time.sleep(0.2)
        work.kill()
        acks = list(vm.acks.queue)
        if "FAILED" in acks:
            return "the workload failed"
        acked = int(acks[-1]) if acks else state
        vm.start()
        lines = vm.root(f"/pc/loop.sh verify {acked}").stdout.splitlines() or ["BAD no answer"]
        print(f"{i + 1}: acknowledged {acked} | {lines[0]}", flush=True)
        if not lines[0].startswith("OK"):
            return 1
        state, good = int(lines[-1].split()[1]), good + 1
    print(f"{good} kills, all survived")
    return 0


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--image", type=Path, required=True)
    p.add_argument("--vorpal", type=Path, required=True)
    sub = p.add_subparsers(dest="mode", required=True)
    s = sub.add_parser("points")
    s.add_argument("--every", type=int, default=1)
    s.add_argument("--control", choices=["1", "2"])
    s = sub.add_parser("kills")
    s.add_argument("count", type=int)
    s.add_argument("--seed", type=int, default=1)
    a = p.parse_args()
    work = Path(tempfile.mkdtemp(prefix="vorpal-powercut-"))
    vm = None
    try:
        vm = VM(a.image, work)
        vm.start()
        tar = subprocess.Popen(["tar", "cz", "-C", payload(a.vorpal, work), "."], stdout=subprocess.PIPE)
        subprocess.run([*vm.ssh, "sudo mkdir -p /pc && sudo tar xz -C /pc --no-same-owner"], stdin=tar.stdout, check=True)
        sys.exit(points(vm, a) if a.mode == "points" else kills(vm, a))
    finally:
        if vm:
            vm.cut()
        shutil.rmtree(work)


if __name__ == "__main__":
    main()
