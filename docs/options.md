# Settings of unit files

rustysd reads the unit files of systemd as they are. This is the list of the settings
that it applies, those that it reads and does not apply, and where it differs.
`tests/options.rs` has a test for every setting of the first part, and fails if this
page, the source and the tests do not have the same names.

A setting with a bad value, an unknown setting and an unknown section cost only
themselves: they are named in the log with file and line, and the unit is used without
them. `rustysd --check=NAME` prints the same without starting anything.

## Kinds of units

| Kind | What rustysd does |
|---|---|
| `.service`, `.socket`, `.timer`, `.target` | all of it, as below |
| `.device` | `dev-ttyS0.device` is up while `/dev/ttyS0` exists; it is looked at every 250 ms while something waits for it, and every 5 s after that; the wait ends after 90 s |
| `.mount` | up if something is mounted there; PID 1 mounts, rustysd does not (#5) |
| `.slice` | always up; it names a control group |
| `.path` (#3), `.automount`, `.swap` (#5), `.scope` | not loaded; the log says so |

Where a target is not in a file, rustysd has it built in (`units/`), and so is
`systemd-tmpfiles-setup.service` and `systemd-tmpfiles-clean.timer` ([tmpfiles.md](tmpfiles.md)).

## Applied

**[Unit]** `Description`, `Documentation`, `Wants`, `Requires`, `Requisite`, `BindsTo`, `PartOf`,
`Conflicts`, `Before`, `After`, `OnFailure`, `OnSuccess`, `DefaultDependencies`,
`AllowIsolate`, `RefuseManualStart`, `RefuseManualStop`, `IgnoreOnIsolate`,
`StartLimitIntervalSec`, `StartLimitInterval`, `StartLimitBurst`, `X-BootStage`.

`X-BootStage` is rustysd's own: the stage of the boot screen that the unit belongs to
([protocols.md](protocols.md)).

**Conditions**, each also as `Assert...`:
`ConditionArchitecture`, `ConditionCapability`, `ConditionDirectoryNotEmpty`,
`ConditionEnvironment`, `ConditionFileIsExecutable`, `ConditionFileNotEmpty`,
`ConditionFirstBoot`, `ConditionGroup`, `ConditionHost`, `ConditionKernelCommandLine`,
`ConditionKernelVersion`, `ConditionNeedsUpdate`, `ConditionPathExists`,
`ConditionPathExistsGlob`, `ConditionPathIsDirectory`, `ConditionPathIsMountPoint`,
`ConditionPathIsReadWrite`, `ConditionPathIsSocket`, `ConditionPathIsSymbolicLink`,
`ConditionSecurity`, `ConditionUser`, `ConditionVirtualization`.

**[Install]** `WantedBy`, `RequiredBy`, `Also`, `Alias`, `DefaultInstance`.

**[Service]** `Type`, `RemainAfterExit`, `GuessMainPID`, `PIDFile`, `ExecCondition`, `ExecStartPre`,
`ExecStart`, `ExecStartPost`, `ExecReload`, `ExecStop`, `ExecStopPost`, `ReloadSignal`,
`Restart`, `RestartSec`, `SuccessExitStatus`, `RestartPreventExitStatus`,
`RestartForceExitStatus`, `TimeoutStartSec`, `TimeoutStopSec`, `TimeoutSec`,
`RuntimeMaxSec`, `WatchdogSec`, `NotifyAccess`, `Sockets`, `StartLimitInterval`,
`StartLimitBurst`.

**Execution**, systemd.exec(5): `User`, `Group`, `SupplementaryGroups`, `WorkingDirectory`, `RootDirectory`,
`Environment`, `EnvironmentFile`, `PassEnvironment`, `UnsetEnvironment`,
`StandardInput`, `StandardOutput`, `StandardError`, `TTYPath`, `TTYReset`, `TTYVHangup`,
`SyslogIdentifier`, `SyslogFacility`, `SyslogLevel`, `SyslogLevelPrefix`, `UMask`,
`Nice`, `OOMScoreAdjust`, `LimitCPU`, `LimitFSIZE`, `LimitDATA`, `LimitSTACK`,
`LimitCORE`, `LimitRSS`, `LimitNOFILE`, `LimitAS`, `LimitNPROC`, `LimitMEMLOCK`,
`LimitLOCKS`, `LimitSIGPENDING`, `LimitMSGQUEUE`, `LimitNICE`, `LimitRTPRIO`,
`LimitRTTIME`, `IgnoreSIGPIPE`, `NoNewPrivileges`, `CapabilityBoundingSet`,
`AmbientCapabilities`, `RuntimeDirectory`, `StateDirectory`, `CacheDirectory`,
`LogsDirectory`, `ConfigurationDirectory`, `RuntimeDirectoryMode`, `StateDirectoryMode`,
`CacheDirectoryMode`, `LogsDirectoryMode`, `ConfigurationDirectoryMode`,
`RuntimeDirectoryPreserve`.

**Ending**, systemd.kill(5): `KillMode`, `KillSignal`, `FinalKillSignal`, `SendSIGHUP`, `SendSIGKILL`.

**Resources**, systemd.resource-control(5): `Slice`, `Delegate`, `MemoryMin`, `MemoryLow`, `MemoryHigh`, `MemoryMax`,
`MemorySwapMax`, `TasksMax`, `CPUQuota`, `CPUWeight`, `IOWeight`.

**[Socket]** `ListenStream`, `ListenDatagram`, `ListenSequentialPacket`, `ListenFIFO`, `Accept`,
`Service`, `FileDescriptorName`, `Backlog`, `BindIPv6Only`, `BindToDevice`,
`SocketUser`, `SocketGroup`, `SocketMode`, `DirectoryMode`, `MaxConnections`,
`MaxConnectionsPerSource`, `KeepAlive`, `NoDelay`, `FreeBind`, `ReusePort`,
`ReceiveBuffer`, `SendBuffer`, `RemoveOnStop`, `Symlinks`, `TriggerLimitIntervalSec`,
`TriggerLimitBurst`.
The settings of execution, ending and resources are those of the service.

**[Timer]** `OnActiveSec`, `OnBootSec`, `OnStartupSec`, `OnUnitActiveSec`, `OnUnitInactiveSec`,
`OnCalendar`, `AccuracySec`, `RandomizedDelaySec`, `FixedRandomDelay`, `Persistent`,
`Unit`, `RemainAfterElapse`.

## Read and not applied

rustysd names each of these in the log when a unit has one: the service runs, and
**without** the protection or the limit that the setting asks for.

`AppArmorProfile`, `BindPaths`, `BindReadOnlyPaths`, `BlockIOAccounting`,
`CPUAccounting`, `CPUAffinity`, `CPUSchedulingPolicy`, `CPUSchedulingPriority`,
`CollectMode`, `DeviceAllow`, `DevicePolicy`, `DynamicUser`, `ExecPaths`,
`ExecSearchPath`, `FailureAction`, `FileDescriptorStoreMax`, `IOAccounting`,
`IOSchedulingClass`, `IOSchedulingPriority`, `IPAccounting`, `IPAddressAllow`,
`IPAddressDeny`, `InaccessiblePaths`, `JobTimeoutSec`, `KeyringMode`, `LoadCredential`,
`LoadCredentialEncrypted`, `LockPersonality`, `ManagedOOMMemoryPressure`,
`ManagedOOMSwap`, `MemoryAccounting`, `MemoryDenyWriteExecute`, `MemoryPressureWatch`,
`MountAPIVFS`, `MountFlags`, `NoExecPaths`, `OOMPolicy`, `PAMName`, `Personality`,
`PrivateDevices`, `PrivateIPC`, `PrivateMounts`, `PrivateNetwork`, `PrivatePIDs`,
`PrivateTmp`, `PrivateUsers`, `ProcSubset`, `PropagatesReloadTo`, `PropagatesStopTo`,
`ProtectClock`, `ProtectControlGroups`, `ProtectHome`, `ProtectHostname`,
`ProtectKernelLogs`, `ProtectKernelModules`, `ProtectKernelTunables`, `ProtectProc`,
`ProtectSystem`, `ReadOnlyPaths`, `ReadWritePaths`, `RestartMaxDelaySec`,
`RestartSteps`, `RestrictAddressFamilies`, `RestrictFileSystems`, `RestrictNamespaces`,
`RestrictRealtime`, `RestrictSUIDSGID`, `RootImage`, `SELinuxContext`, `SecureBits`,
`SetCredential`, `StandardInputData`, `StandardInputText`, `StopWhenUnneeded`,
`SuccessAction`, `SystemCallArchitectures`, `SystemCallErrorNumber`, `SystemCallFilter`,
`SystemCallLog`, `TTYVTDisallocate`, `TasksAccounting`, `TemporaryFileSystem`,
`TimerSlackNSec`, `TimeoutAbortSec`, `UpheldBy`, `Upholds`, `WakeSystem`.

These have nothing to say to rustysd and are not logged:
`ImportCredential`, `RequiresMountsFor`, `SourcePath`, `UtmpIdentifier`, `UtmpMode`,
`WantsMountsFor`.
`CREDENTIALS_DIRECTORY` is not set, so a path that begins with it is not found.

## Differences from systemd

- `Type=dbus` is refused: there is no message bus. The unit is not started, and says so.
- `AccuracySec` is read, and timers elapse at their exact time all the same.
- An ordering cycle does not remove a unit from the start. One order of the cycle is not
  waited for, and the log names it.
- A unit that is started waits until the units that it conflicts with have stopped. With
  systemd `Conflicts=` has no order, so `sshd.socket` can find its port still taken.
- There are no presets. The column of `systemctl list-unit-files` is `-`.
- Without control groups (cgroup v2) the processes of a unit are found by their parents,
  their session and `INVOCATION_ID` in their environment. A daemon that makes a session of
  its own is lost after a crash of rustysd if the kernel has no `/proc/PID/environ` and the
  unit no `PIDFile=`. Settings of resources are not applied then.
- `/run/systemd/system` is not made. Programs take that directory as the sign that systemd
  runs, and then talk to its D-Bus interface, which is not there.
