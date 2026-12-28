# launchd-run

`systemd-run` for macOS: run a command as a transient launchd job.

```bash
# Run in the background; output goes to ~/Library/Logs/launchd-run/<unit>.log
launchd-run -d make -j8

# Wait for it, and exit with its status
launchd-run --wait --collect cargo test

# Use it in a pipeline
printf 'b\na\n' | launchd-run --pipe --collect --quiet sort

# An interactive shell outside your terminal's process tree
launchd-run --pty --collect --same-dir zsh

# Later
launchd-run --unit=reminder --on-active='1h 30m' say 'stand up'
```

A unit is an ordinary launchd job, so `launchctl` manages it:

```bash
launchctl print gui/$UID/reminder
```

```bash
launchctl kill SIGHUP gui/$UID/reminder
```

```bash
launchctl bootout gui/$UID/reminder
```

`bootout` stops and removes the unit.

`kill` reaches only the unit's main process, which is your command: nothing else in the unit gets
the signal, and nothing is killed for ignoring it. While a unit is still waiting for `--on-active`,
its main process is `launchd-run`, which cancels on SIGTERM, SIGINT or SIGQUIT and ignores the rest.

## What carries over from systemd-run

- A unit that succeeds is unloaded. A unit that fails stays loaded, so you can inspect it.
  `--collect` removes it too, and `--remain-after-exit` keeps even successful ones.
- Processes left over when the main one exits get SIGTERM, then SIGKILL.
- The command doesn't inherit your environment. Pass what it needs with `-E`.
- The working directory is your home directory (`/` with `--system`) unless you say otherwise.
- The command is looked up in *your* `PATH`.

## What's different

- **No cgroups.** A unit is a process group (a terminal session with `--pty`). A process that
  leaves it, such as by calling `setsid(2)`, escapes. There's no way to limit a unit's memory
  or CPU: `-p` takes launchd.plist(5) keys, not systemd properties.
- **Stopping reaches the command first.** `bootout` sends SIGTERM to the command alone, then
  SIGKILL after `ExitTimeOut` (5 seconds by default, 60 at most). Once the command has exited,
  whatever it left behind gets SIGTERM, then SIGKILL after as long again
  (`-p AbandonProcessGroup=true` leaves it be). systemd by default signals everything at once.
  `bootout` returns once the command is gone, so some of that may still be going on; `launchd-run`
  waits for it to finish before using the unit's name again.
- **No resource figures.** `--wait` reports how the command ended and how long it ran, but not its
  CPU time or peak memory, which at exit only the command's parent is told.
- **launchd's defaults apply.** The command's own `PATH` is `/usr/bin:/bin:/usr/sbin:/sbin`
  (try `-E PATH`), it can open 256 files (`-p SoftResourceLimits.NumberOfFiles=N`), and its CPU
  and I/O are lightly throttled (`-p ProcessType=Interactive` lifts that).
- **Privacy protections apply to launchd jobs**, as launchd.plist(5) warns. A unit may be
  refused files that your terminal can read.
- **No journal.** Output that isn't connected to you goes to a log file.
- **Signals to an attached `launchd-run` reach the whole unit** with `--pipe` and `--pty`, so
  Ctrl-C works in a pipeline, and SIGTERM comes with a deadline of `ExitTimeOut`. With `--wait`
  alone, Ctrl-C only stops waiting. Before the command has started, a signal cancels it. Signals
  you had ignored, as with `nohup`, stay ignored.
- **`--pty` input is typing.** Piped input goes through a terminal, so control characters in it
  do what they would if typed. Use `--pipe` to move data.
- **Exit status** of a command killed by signal N is 128+N, as in a shell.
- **Timers** are limited to `--on-active`. There's no `--on-calendar`, and units don't survive a
  reboot or, in a graphical session, logging out. Time spent asleep shouldn't count towards a delay,
  going by the clock it's measured with, but that's untested.
- **Not supported:** `--scope`, `--shell`, slices, sockets, path units, restarting.

Running a unit as another user isn't supported.

## How it works

The job that launchd starts is `launchd-run` itself. The client listens on a private Unix socket,
loads the job with `launchctl bootstrap`, and hands it the command, its environment, and (for
`--pipe` and `--pty`) the file descriptors. None of that is written to disk. The job then forks a
supervisor off to one side and `exec`s your command, so that the command is the process launchd
started. The supervisor waits for it to exit, reports its status, kills what it left behind, and
unloads the job.

The command has no `launchd-run` above it because macOS shows less of the network to a process
with an ad-hoc signed ancestor: as observed on macOS 27.3, `arp -an` and `netstat -anp tcp` then
list nothing. `launchd-run` is ad-hoc signed unless you sign it yourself. A command that is itself
ad-hoc signed is restricted however it's started. It also means macOS holds the command
responsible for its own privacy permissions, not `launchd-run`.

The `-p` keys that are about your command rather than the job, such as `EnvironmentVariables` and
the resource limits, aren't given to launchd either. They're applied as the command starts, and
the ones that can't be are reported, where launchd would have dropped them without a word.

This is needed because launchd on its own doesn't report a job's exit to whoever loaded it,
doesn't connect a job to your terminal, and only sends leftover processes a SIGTERM (as observed
on macOS 27.3).

`launchctl print` output is not a stable interface (its man page says so), so none of it is
parsed.

## Building and testing

```bash
cargo build --release
```

Or with Nix, packaged the [qpkgs](https://github.com/Qyriad/nur-packages) way:

```bash
nix build
```

`nix develop` gives you a shell with the toolchain, and `default.nix` and `shell.nix` work with `nix-build` and `nix-shell`.
qpkgs uses the pipe operator, so that needs turning on: [`pipe-operator`](https://docs.lix.systems/manual/lix/stable/contributing/experimental-features.html) in Lix, [`pipe-operators`](https://nix.dev/manual/nix/latest/development/experimental-features) in Nix.

The end-to-end tests load real jobs into your login session, so they're ignored by default:

```bash
cargo test -- --include-ignored
```

The test of the system domain needs root, so it's only built when asked for. This runs just the test binary under `sudo`, which leaves no root-owned files in `target/`:

```bash
cargo test --config 'target."cfg(all())".runner="sudo"' --features system-tests --test end_to_end -- --include-ignored system_domain
```

## License

Licensed under the [EUPL](LICENSE).
