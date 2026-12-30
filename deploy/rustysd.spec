# deploy/build-rpm.sh gives VERSION, RELEASE, COMMIT and STAGE, which has the files.
%global debug_package %{nil}
%global __os_install_post %{nil}

Name: rustysd
Version: %{VERSION}
Release: %{RELEASE}
Summary: Service manager that reads systemd's unit files, with systemctl and journalctl
License: MIT
URL: https://github.com/glennswest/rustysd
VCS: git:rustysd#%{COMMIT}
AutoReqProv: no
# Fedora's packages with a unit require it. Without a version: one that needs a
# certain systemd is refused.
Provides: systemd
Requires: lite-filesystem

%description
The service manager of StormCOS Lite: one static program that reads systemd's unit
files unchanged, with systemctl and journalctl in it. PID 1 is another program,
which starts it. Built from rustysd %{COMMIT}.

%install
cp -a %{STAGE}/. %{buildroot}/

%files
%attr(0755,root,root) /usr/bin/rustysd
/usr/bin/systemctl
/usr/bin/journalctl
%dir %attr(0755,root,root) /usr/share/licenses/rustysd
%license %attr(0644,root,root) /usr/share/licenses/rustysd/LICENSE
