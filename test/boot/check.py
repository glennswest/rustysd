#!/usr/bin/env python3
"""The checks of the boot test (run.sh): two boots, looked at over SSH and from the
login on the second serial port."""

import argparse
import codecs
import json
import re
import socket
import subprocess
import sys
import time

FAILURES = []


def expect(what, good, detail=""):
    print(("ok   " if good else "FAIL ") + what, flush=True)
    if not good:
        FAILURES.append(what)
        print("     " + str(detail).replace("\n", "\n     "), flush=True)


class Machine:
    def __init__(self, options, name, append=""):
        self.options = options
        self.port = free_port()
        self.log = f"{options.sockets}/{name}.log"
        self.login = f"{options.sockets}/{name}"
        card = f"user,id=a,hostfwd=tcp:127.0.0.1:{self.port}-10.0.2.20:22"
        command = [
            "timeout", "400", "qemu-system-x86_64", "-machine", "q35,accel=kvm:tcg", "-cpu", "max",
            "-m", "1024", "-no-reboot", "-display", "none", "-monitor", "none",
            "-serial", f"file:{self.log}", "-serial", f"unix:{self.login},server=on,wait=off",
            "-kernel", options.kernel, "-initrd", options.initramfs,
            "-append", f"console=ttyS0 quiet panic=-1 selinux=0 {append}",
            "-drive", f"file={options.seed},media=cdrom,readonly=on,format=raw",
            "-netdev", card, "-device", "e1000e,netdev=a,mac=52:54:00:00:00:01",
        ]
        self.process = subprocess.Popen(command, stdin=subprocess.DEVNULL)
        self.number = 0
        self.buffer = ""
        self.decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self.connection = socket.socket(socket.AF_UNIX)
        wait(lambda: self.connection.connect_ex(self.login) == 0, 30, "QEMU")
        self.connection.settimeout(0.5)

    def console(self):
        with open(self.log, encoding="utf-8", errors="replace", newline="") as file:
            return file.read().replace("\r", "")

    def read_until(self, pattern, seconds):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            found = re.search(pattern, self.buffer, re.S)
            if found:
                self.buffer = self.buffer[found.end():]
                return found
            try:
                data = self.connection.recv(65536)
            except TimeoutError:
                continue
            if not data:
                break
            self.buffer += self.decoder.decode(data).replace("\r", "")
        raise TimeoutError(f"no {pattern!r} on the login: {self.buffer[-2000:]!r}")

    def log_in(self, seconds=120):
        """Wait for the prompt, and make the shell one that is easy to read."""
        self.buffer = ""
        end = time.monotonic() + seconds
        while True:
            self.connection.sendall(b"\n")
            try:
                self.read_until(r"# $", 2)
                break
            except TimeoutError:
                if time.monotonic() > end or self.process.poll() is not None:
                    raise
        self.connection.sendall(b"exec bash --noediting --norc\n")
        time.sleep(1)
        self.connection.sendall(b"stty -echo; PS1=; PS2=; echo 'rea'dy\n")
        self.read_until(r"ready\n", 20)

    def run(self, command, seconds=60):
        """The exit status and the output of a command that root types."""
        self.number += 1
        begin, end = f"<{self.number}<", f">{self.number}>"
        line = f"echo '{begin}'; {command}\necho \"{end}$?\"\n"
        self.connection.sendall(line.encode())
        found = self.read_until(rf"{begin}\n(.*?){end}(\d+)\n", seconds)
        return int(found[2]), re.sub("\x1b\\[[0-9;]*m", "", found[1])

    def ssh(self, command):
        return subprocess.run(
            [
                "ssh", "-F", "none", "-i", self.options.key, "-p", str(self.port), "-o", "BatchMode=yes",
                "-o", "IdentitiesOnly=yes", "-o", "StrictHostKeyChecking=no",
                "-o", "UserKnownHostsFile=/dev/null", "-o", "LogLevel=ERROR", "-o", "ConnectTimeout=20",
                "core@127.0.0.1", command,
            ],
            stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=60, check=False,
        )

    def end(self, seconds=60):
        try:
            self.process.wait(seconds)
            return True
        except subprocess.TimeoutExpired:
            self.process.terminate()
            self.process.wait()
            return False


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def wait(test, seconds, what):
    end = time.monotonic() + seconds
    while not test():
        if time.monotonic() > end:
            raise TimeoutError(f"no {what}")
        time.sleep(0.2)


def finished(machine):
    """Wait for the end of the boot, and return the state of the system."""
    state = ""

    def test():
        nonlocal state
        state = machine.run("systemctl is-system-running")[1].strip()
        return state not in ("starting", "offline")

    wait(test, 120, "end of the boot")
    return state


def whole_system(machine):
    machine.log_in()
    state = finished(machine)
    failed = machine.run("systemctl list-units --failed")[1]
    expect("the system is running", state == "running", f"{state}\n{failed}")
    units = "sshd.socket console-login@ttyS1.service network-online.target tinycloudinit.service"
    code, text = machine.run(f"systemctl is-active {units} stormdnf-repolist.timer multi-user.target")
    expect("logins, network, cloud-init, SSH's socket and stormdnf's timer are up", code == 0, text)
    text = machine.run("systemctl is-active sshd.service")[1]
    expect("sshd itself is not", text == "inactive\n", text)
    text = machine.run("cat /proc/sys/kernel/hostname")[1]
    expect("cloud-init has run", text == "boot-test\n", text)
    wait(lambda: machine.run("systemctl is-active sshd-keygen@rsa.service")[1] != "activating\n", 60, "keys")

    print("-- SSH by socket activation")
    for _ in range(2):
        answer = machine.ssh("id -un; systemctl is-active sshd.socket; systemctl status sshd.socket")
        expect("a login over SSH", answer.stdout.startswith("core\nactive\n"), answer)
    print(answer.stdout)
    expect("its socket counts", "Accepted: 2; Connected: 1" in answer.stdout, answer.stdout)
    text = machine.run("journalctl -u 'sshd@*'")[1]
    expect("its log", text.count("Accepted publickey for core") == 2, text)
    print(text)
    wait(lambda: machine.run("systemctl list-units --all --no-legend 'sshd@*'")[1] == "", 20, "end of sshd@")
    expect("nothing is left of the connections", True)

    print("-- sshd as a service")
    code, text = machine.run("systemctl start sshd; systemctl status sshd")
    print(text)
    expect("it runs", code == 0 and "● sshd.service - OpenSSH server daemon" in text, text)
    expect("it said that it is ready", "Active: active (running) since" in text, text)
    expect("its control group", "CGroup: /system.slice/sshd.service" in text and "Tasks:" in text, text)
    text = machine.run("systemctl is-active sshd.socket")[1]
    expect("its socket has made way", text == "inactive\n", text)
    answer = machine.ssh("echo hello")
    expect("a login over SSH", answer.stdout == "hello\n", answer)
    code, text = machine.run("systemctl reload sshd; journalctl -u sshd")
    print(text)
    expect("journalctl -u sshd", "Server listening on" in text and "Accepted publickey for core" in text, text)
    answer = machine.ssh("echo again")
    expect("a login after the reload", answer.stdout == "again\n", answer)
    code, text = machine.run("systemctl start sshd.socket && systemctl is-active sshd.socket sshd")
    expect("back to the socket", text == "active\ninactive\n", text)

    print("-- the rest")
    text = machine.run("journalctl -u stormdnf-repolist -o cat; systemctl list-timers")[1]
    print(text)
    expect("the timer has started stormdnf", "boot-test Repository of the boot test" in text, text)
    text = machine.run("journalctl -k -n 5 -o cat; journalctl -b -p warning")[1]
    print(text)
    text = machine.run("journalctl -k")[1]
    expect("the kernel's log", "Linux version" in text, text[:2000])
    _, text = machine.run("cat /run/boot-status")
    stages = {line["stage"]: line["state"] for line in map(json.loads, text.splitlines())}
    names = ["Hardware", "Storage", "Network", "System services"]
    expect("the boot status", stages == dict.fromkeys(names, "done"), text)
    expect("the boot status on the console", "Network: done\n" in machine.console(), machine.console())
    code, text = machine.run(
        "printf '[Service]\\nExecStart=/bin/sleep 1000\\nMemoryMax=32M\\nTasksMax=9\\n'"
        " >/etc/systemd/system/limit.service; systemctl start limit;"
        " cat /sys/fs/cgroup/system.slice/limit.service/{memory.max,pids.max}"
    )
    expect("limits of a control group", text == "33554432\n9\n", text)

    print("-- another user")
    code, text = machine.run("systemctl start as-nobody || journalctl -u as-nobody; journalctl -o cat -t bash -u as-nobody")
    lines = text.splitlines()
    expect("User=", lines[:3] == ["nobody nobody /", "/var/lib/n 65534", "10"], text)
    expect("the capabilities", "CapEff:\t0000000000000400" in lines and "CapBnd:\t0000000000000401" in lines, text)
    expect("NoNewPrivileges=", "NoNewPrivs:\t1" in lines, text)
    expect("a command with + is root's", lines[-1:] == ["root"], text)
    code, text = machine.run(
        "printf '[Service]\\nType=oneshot\\nUser=nobody\\nExecStart=/bin/sh -c \"systemctl is-system-running; systemctl stop sshd.socket\"\\n'"
        " >/etc/systemd/system/ask.service; systemctl start ask; journalctl -o cat -u ask; systemctl is-active sshd.socket"
    )
    denied = "unknown" in text and "Failed to connect to rustysd: Permission denied" in text
    expect("only root may ask rustysd", denied and text.endswith("\nactive\n"), text)
    code, text = machine.run("systemctl start no-such-user; systemctl show -P ExecMainStatus no-such-user")
    expect("a user that does not exist", text.endswith("217\n"), text)
    machine.run("systemctl reset-failed no-such-user")

    print("-- rustysd dies")
    pid = re.findall(r"init: rustysd is process (\d+)", machine.console())[-1]
    machine.connection.sendall(f"kill -KILL {pid}\n".encode())
    wait(lambda: machine.console().count("init: rustysd is process") == 2, 30, "second rustysd")
    machine.log_in()
    state = finished(machine)
    expect("it is back, and everything with it", state == "running", machine.run("systemctl --failed")[1])
    answer = machine.ssh("echo hello")
    expect("a login over SSH", answer.stdout == "hello\n", answer)

    machine.connection.sendall(b"systemctl reboot\n")
    expect("systemctl reboot ends the machine", machine.end(), machine.console())
    text = machine.console()
    expect("rustysd stopped everything first", "init: reboot\n" in text and "rustysd ended with status 0x0\n" in text, text)


def no_network(machine):
    machine.log_in()
    state = finished(machine)
    expect("the system is degraded, and there is a login", state == "degraded", state)
    text = machine.console()
    print(text)
    expect("the console says why", "Network failed: no DHCP answer on eth0\n" in text, text)
    text = machine.run("cat /run/boot-status")[1]
    expect("the boot status says why", '"reason":"no DHCP answer on eth0"' in text, text)
    machine.connection.sendall(b"systemctl poweroff\n")
    expect("systemctl poweroff ends the machine", machine.end(), machine.console())


def main():
    parser = argparse.ArgumentParser()
    for name in ("kernel", "initramfs", "seed", "key", "sockets"):
        parser.add_argument(f"--{name}", required=True)
    options = parser.parse_args()
    for name, append, checks in (("whole", "", whole_system), ("nonet", "nonet", no_network)):
        print(f"== boot test: {name} ==", flush=True)
        machine = Machine(options, name, append)
        try:
            checks(machine)
        except (TimeoutError, OSError, subprocess.TimeoutExpired) as error:
            expect(f"{name}: to the end", False, f"{error}\n{machine.console()}")
        finally:
            if machine.process.poll() is None:
                machine.process.terminate()
                machine.process.wait()
    if FAILURES:
        print(f"== boot test FAILED: {len(FAILURES)} ==\n" + "\n".join(FAILURES))
        sys.exit(1)
    print("== BOOT-TEST-PASSED ==")


main()
