#!/usr/bin/env python3
"""The checks of the boot test (run.sh): three boots, looked at over SSH and from the
login on the second serial port."""

import argparse
import codecs
import json
import re
import socket
import subprocess
import sys
import threading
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
        self.monitor = f"{options.sockets}/{name}.qmp"
        card = f"user,id=a,hostfwd=tcp:127.0.0.1:{self.port}-10.0.2.20:22"
        command = [
            "timeout", "400", "qemu-system-x86_64", "-machine", "q35,accel=kvm:tcg", "-cpu", "max",
            "-m", "1024", "-no-reboot", "-display", "none", "-monitor", "none",
            "-serial", f"file:{self.log}", "-serial", f"unix:{self.login},server=on,wait=off",
            "-qmp", f"unix:{self.monitor},server=on,wait=off",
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

    def press_power_button(self):
        """The ACPI power button, as that of a front panel or a BMC."""
        with socket.socket(socket.AF_UNIX) as monitor:
            monitor.settimeout(20)
            monitor.connect(self.monitor)
            with monitor.makefile("rw") as stream:
                stream.readline()
                for command in ("qmp_capabilities", "system_powerdown"):
                    stream.write(json.dumps({"execute": command}) + "\n")
                    stream.flush()
                    while "return" not in (answer := json.loads(stream.readline())):
                        if "error" in answer:
                            raise OSError(f"QEMU: {answer}")

    def end(self, seconds=60):
        try:
            self.process.wait(seconds)
            return True
        except subprocess.TimeoutExpired:
            self.process.terminate()
            self.process.wait()
            return False


class LogServer:
    """A syslog server on this machine, which the guest reaches at 10.0.2.2."""

    def __init__(self):
        self.socket = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.socket.bind(("127.0.0.1", 0))
        self.port = self.socket.getsockname()[1]
        self.lines = []
        threading.Thread(target=self.listen, daemon=True).start()

    def listen(self):
        while True:
            self.lines.append(self.socket.recv(65536).decode(errors="replace"))

    def has(self, *parts):
        return any(all(part in line for part in parts) for line in self.lines)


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


FEDORAS = "/usr/libexec/systemd/journalctl --no-pager"
NATIVE = r"""logger --journald <<X
MESSAGE_ID=0123456789abcdef0123456789abcdef
MESSAGE=native from logger
PRIORITY=4
FOO=bar
X
"""


def verify(machine, what):
    """Fedora's journalctl checks every file of the log."""
    code, text = machine.run(
        f"for f in /var/log/journal/*/*.journal; do {FEDORAS} --verify --file $f 2>&1; done | cat; ls -l /var/log/journal/*"
    )
    good = "PASS: /var/log/journal/" in text and "FAIL" not in text
    expect(what, code == 0 and good, text)


def stored(machine, match):
    """Wait for a message: logger ends when it is sent, and not when it is in the log."""
    begin = time.monotonic()
    wait(lambda: machine.run(f"journalctl -q -o cat {match}")[1] != "", 20, f"{match} in the log")
    print(f"     {match} is there after {time.monotonic() - begin:.1f} s")


def the_journal(machine, server):
    print("-- the journal, ours and Fedora's")
    machine.run(NATIVE)
    stored(machine, "FOO=bar")
    code, text = machine.run("journalctl -o json FOO=bar")
    print(text)
    try:
        entry = json.loads(text)
    except ValueError:
        entry = {}
    wanted = {"MESSAGE": "native from logger", "PRIORITY": "4", "SYSLOG_IDENTIFIER": "logger",
              "MESSAGE_ID": "0123456789abcdef0123456789abcdef", "_TRANSPORT": "journal", "_UID": "0"}
    expect("sd_journal_send has its fields in the log", wanted.items() <= entry.items(), text)
    machine.run("printf 'x%.0s' {1..300000} >/tmp/long;"
                " { echo MESSAGE=long; echo MARK=1; echo LONG=$(</tmp/long); } | logger --journald")
    stored(machine, "MARK=1")
    code, text = machine.run("journalctl -o cat --output-fields=LONG MARK=1 | { read -r a; echo ${#a}; }")
    expect("one that is too large for a datagram too", text == "300000\n", text[:2000])
    verify(machine, "Fedora's journalctl finds no fault in our files")
    # The same questions to both. What comes in meanwhile is not asked for.
    for question in ("-o cat -u stormdnf-repolist", "-o short-iso-precise -u 'sshd@*'", "-k -o cat -n 300",
                     "-o cat -p warning -t kernel", "-o json-pretty FOO=bar", "-o export FOO=bar", "-o verbose FOO=bar",
                     "-F _TRANSPORT"):
        ours = machine.run(f"journalctl -q {question} | cat")[1]
        theirs = machine.run(f"{FEDORAS} -q {question} | cat")[1]
        if "json" in question:
            same = json.loads(ours) == json.loads(theirs)
        else:
            same = sorted(ours.splitlines()) == sorted(theirs.splitlines())
        expect(f"both say the same: journalctl {question}", same and ours != "", f"{ours[:3000]}\n-- Fedora's:\n{theirs[:3000]}")
    ours, theirs = (machine.run(f"{name} --list-boots | cat")[1] for name in ("journalctl", FEDORAS))
    same = [line.split()[:2] for line in ours.splitlines()] == [line.split()[:2] for line in theirs.splitlines()]
    expect("both know the same boots", same and len(ours.splitlines()) == 2, ours + theirs)

    # journald itself, with a /run of its own.
    script = (
        "mount -t tmpfs t /run; mkdir -p /run/log/journal /run/systemd/journal /run/systemd/journald.conf.d; "
        "printf '[Journal]\\nReadKMsg=no\\nAudit=no\\nStorage=volatile\\n' >/run/systemd/journald.conf.d/a.conf; "
        "/usr/libexec/systemd/systemd-journald 2>/dev/null & p=$!; sleep 2; "
        "{ echo MESSAGE=from journald; echo THEIRS=1; } | logger --journald; "
        "{ echo LONG=$(</tmp/long); echo MESSAGE=long; } | logger --journald; "
        "sleep 1; kill $p; wait $p; cp -r /run/log/journal /tmp/theirs"
    )
    machine.run(f"unshare -m bash -c \"$(cat <<'S'\n{script}\nS\n)\"")
    code, text = machine.run("journalctl -D /tmp/theirs -o cat THEIRS=1; "
                             "journalctl -D /tmp/theirs -o cat --output-fields=LONG MESSAGE=long | { read -r a; echo ${#a}; }")
    expect("our journalctl reads the files of Fedora's journald", text == "from journald\n300000\n", text[:2000])

    print("-- the log server")
    wait(lambda: server.has("native from logger"), 20, "message at the log server")
    expect("it has the boot from the kernel's first line", server.has(" kernel - - - Linux version"), "\n".join(server.lines[:20]))
    good = re.fullmatch(r"<12>1 2\S+Z boot-test logger \d+ - - native from logger", next(
        line for line in server.lines if "native from logger" in line))
    expect("its lines are RFC 5424", good is not None, [line for line in server.lines if "native" in line])


def the_temporary_files(machine):
    print("-- tmpfiles.d")
    names = "/run/mysqld /var/lib/mysql /var/log/mysql /var/log/mysql/mysql.log /run/httpd /run/httpd/htcacheclean"
    text = machine.run(f"stat -c '%n %a %U %G' {names}")[1]
    wanted = ("/run/mysqld 755 mysql mysql\n/var/lib/mysql 755 mysql mysql\n/var/log/mysql 750 mysql mysql\n"
              "/var/log/mysql/mysql.log 640 mysql mysql\n/run/httpd 710 root apache\n/run/httpd/htcacheclean 700 apache apache\n")
    expect("what Fedora's mysql-server and httpd need is there", text == wanted, text)
    code, text = machine.run("systemctl is-active systemd-tmpfiles-setup needs-run; cat /run/mysqld/started")
    expect("before a service starts", text == "active\nactive\nmysql\n", text + machine.run("journalctl -b -u needs-run")[1])
    # The way of an installation: stormdnf runs the command after it.
    code, text = machine.run("printf 'd /run/later 0750 mysql apache\n' >/etc/tmpfiles.d/later.conf 2>&1 ||"
                             " { mkdir -p /etc/tmpfiles.d; printf 'd /run/later 0750 mysql apache\n' >/etc/tmpfiles.d/later.conf; };"
                             " systemd-tmpfiles --create; echo $?; stat -c '%a %U %G' /run/later")
    expect("systemd-tmpfiles --create by hand", text.endswith("0\n750 mysql apache\n"), text)
    code, text = machine.run("bash /usr/share/compare/compare.sh", 120)
    print(text)
    expect("ours and Fedora's do the same", code == 0 and "SAME: 6\n" in text, text)


    text = machine.run("systemctl list-timers --no-pager; systemctl start systemd-tmpfiles-clean && systemctl show -p Result systemd-tmpfiles-clean")[1]
    expect("the timer that cleans", "systemd-tmpfiles-clean.timer" in text and "Result=success\n" in text, text)


def the_analysis(machine):
    print("-- systemd-analyze")
    text = machine.run("systemd-analyze; systemd-analyze blame | cat; systemd-analyze critical-chain | cat")[1]
    print(text)
    pattern = r"Startup finished in [\d.]+m?s \(kernel and init\) \+ (\d+min )?[\d.]+m?s \(userspace\) = .*s\nmulti-user\.target reached after .*s in userspace\.\n"
    expect("how long the start took", re.match(pattern, text), text)
    expect("the units that took time", re.search(r"^ *[\d.]+(us|ms|s) systemd-tmpfiles-setup\.service$", text, re.M), text)
    expect("the critical chain", re.search(r"^multi-user\.target @.*\n└─", text, re.M), text)
    # The same questions to Fedora's. What says how far away a time is may differ by a second.
    for question in ("timespan 1h30min 1.5s 0 43us 90061s infinity", "exit-status", "exit-status 65 9 SUCCESS",
                     "calendar --base-time='2026-12-31 UTC' --iterations=3 '*-*-* 03:00' 'Mon..Fri 9:00/30' monthly '2020-01-01'",
                     "timestamp '2026-12-31 05:06:07' @1798715167"):
        ours, theirs = (machine.run(f"{command} {question} 2>&1 | cat")[1] for command in
                        ("systemd-analyze", "/usr/libexec/systemd/systemd-analyze"))
        ours, theirs = (re.sub(r"From now: .*", "From now", text) for text in (ours, theirs))
        expect(f"systemd-analyze {question}", ours and ours == theirs, f"ours:\n{ours}\nFedora's:\n{theirs}")
    text = machine.run("systemd-analyze verify sshd.service sshd.socket stormdnf-repolist.timer; echo $?")[1]
    expect("verify finds nothing wrong in Fedora's units", text.endswith("0\n") and "not executable" not in text, text)
    text = machine.run("printf '[Unit]\\nRequires=gone.service\\n[Service]\\nExecStart=/no/such\\n' >/run/bad.service;"
                       " systemd-analyze verify /run/bad.service; echo $?")[1]
    wanted = ("bad.service: Failed to create bad.service/start: Unit gone.service not found.\n"
              "bad.service: Command /no/such is not executable: No such file or directory\n1\n")
    expect("and what is wrong in a bad one", text == wanted, text)
    text = machine.run("rsdctl is-active sshd.socket")[1]
    expect("rsdctl is systemctl", text == "active\n", text)


def whole_system(machine, server):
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

    the_temporary_files(machine)
    the_analysis(machine)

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

    the_journal(machine, server)

    print("-- another user")
    code, text = machine.run("systemctl start as-nobody || journalctl -u as-nobody; journalctl -o cat -t bash -u as-nobody")
    lines = text.splitlines()
    expect("User=", lines[:3] == ["nobody nobody /", "/var/lib/n 65534", "10"], text)
    expect("the capabilities", "CapEff:\t0000000000000400" in lines and "CapBnd:\t0000000000000401" in lines, text)
    expect("NoNewPrivileges=", "NoNewPrivs:\t1" in lines, text)
    expect("a command with + is root's", lines[-1:] == ["root"], text)
    code, text = machine.run("systemctl start no-such-user; systemctl show -P ExecMainStatus no-such-user")
    expect("a user that does not exist", text.endswith("217\n"), text)
    machine.run("systemctl reset-failed no-such-user")

    print("-- rustysd dies")
    # The next one reads this.
    machine.run("mkdir -p /etc/systemd/logind.conf.d;"
                " printf '[Login]\\nHandlePowerKey=ignore\\n' >/etc/systemd/logind.conf.d/a.conf")
    pid = re.findall(r"init: rustysd is process (\d+)", machine.console())[-1]
    machine.connection.sendall(f"kill -KILL {pid}\n".encode())
    wait(lambda: machine.console().count("init: rustysd is process") == 2, 30, "second rustysd")
    machine.log_in()
    state = finished(machine)
    expect("it is back, and everything with it", state == "running", machine.run("systemctl --failed")[1])
    answer = machine.ssh("echo hello")
    expect("a login over SSH", answer.stdout == "hello\n", answer)
    text = machine.run("systemctl is-active systemd-tmpfiles-setup needs-run; stat -c '%a %U' /run/mysqld")[1]
    expect("the directories in /run too", text == "active\nactive\n755 mysql\n", text)
    code, text = machine.run("ls /var/log/journal/*; journalctl -o cat FOO=bar")
    expect("the log of the first one is set aside, and read", ".journal~" in text and "native from logger" in text, text)
    verify(machine, "the files of the second one are good")

    machine.press_power_button()
    ignored = "Power key pressed. HandlePowerKey= says to ignore it."
    wait(lambda: ignored in machine.run("journalctl -b -o cat -t rustysd")[1], 20, "press in the log")
    time.sleep(2)
    expect("HandlePowerKey=ignore", machine.run("systemctl is-system-running")[1] == "running\n", machine.console())

    machine.connection.sendall(b"systemctl reboot\n")
    expect("systemctl reboot ends the machine", machine.end(), machine.console())
    text = machine.console()
    expect("rustysd stopped everything first", "init: reboot\n" in text and "rustysd ended with status 0x0\n" in text, text)


def no_network(machine, _server):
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


def power_button(machine, _server):
    machine.log_in()
    finished(machine)
    text = machine.run("journalctl -o cat -t rustysd | cat; cat /proc/bus/input/devices")[1]
    print(text)
    expect("the power button is watched", re.search(r"Watching the power key on /dev/input/event\d+ \(Power Button\)", text), text)
    begin = time.monotonic()
    machine.press_power_button()
    expect("a press ends the machine", machine.end(), machine.console())
    print(f"     after {time.monotonic() - begin:.1f} s")
    text = machine.console()
    expect("rustysd stopped everything first", "init: poweroff\n" in text and "rustysd ended with status 0x0\n" in text, text)


def main():
    parser = argparse.ArgumentParser()
    for name in ("kernel", "initramfs", "seed", "key", "sockets"):
        parser.add_argument(f"--{name}", required=True)
    options = parser.parse_args()
    server = LogServer()
    log = f"stormpump.syslog=10.0.2.2:{server.port}"
    for name, append, checks in (("whole", log, whole_system), ("nonet", "nonet", no_network),
                                 ("button", "", power_button)):
        print(f"== boot test: {name} ==", flush=True)
        machine = Machine(options, name, append)
        try:
            checks(machine, server)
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
