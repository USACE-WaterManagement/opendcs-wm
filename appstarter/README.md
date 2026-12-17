# appstarter

Runs the OpenDCS java applications this container is configured for, and keeps
them running. One container can host several offices and several compproc
instances, which OpenDCS does not handle on its own yet, so this program is the
container entrypoint until it does.

Rust port of the original Go program. It is a drop in replacement: same
command line, same profile files, same `decodes.properties` output, same log
channels.

## What it does

1. Loads `.env` from the working directory if present (it overrides the
   environment it was started with, like the Go version did).
2. Reads the OpenDCS environment, see the table below.
3. Renders `templates/decodes.properties.template` into `utility.profile` and
   runs `mil.usace.army.opendcs.support.ListCompApps` against it.
4. Keeps the computation applications whose `cwbi-app` property equals
   `APPLICATION_NAME`. If none are tagged, `APPLICATION_NAME` is used as the
   only application.
5. Renders one profile per application, `<appName>.profile`.
6. For each profile writes a java options file, `args-<OFFICE>-<appName>`, with
   the class path (every `*.jar` under `DCSTOOL_USERDIR`, then every `*.jar`
   under `DCSTOOL_HOME`) and the system properties OpenDCS expects, then starts
   `java @args-<OFFICE>-<appName> <MainClass> -P <profile> -a <appName>`.
7. Copies each application's output as it arrives and checks every 5 seconds
   whether they are still alive. An application that has exited, cleanly or not,
   is started again after a short delay that doubles for every consecutive
   failure, so an application that cannot work keeps the container busy instead
   of bringing it down. Once no application is running and none of them will be
   started again it exits with a failure status so the container runtime
   replaces the pod.

## Usage

```sh
appstarter <MainClass>
```

`<MainClass>` is the java class to start, for example
`mil.usace.army.cwms.compcomp.CompProcessor` for compproc. Arguments after the
class are ignored, the container runtime sometimes appends its own.

### Environment

| Variable | Used for | Required |
| --- | --- | --- |
| `DCSTOOL_HOME` | OpenDCS install directory, searched for jars | yes, must exist |
| `DCSTOOL_USERDIR` | District user directory, searched for jars first | yes, must exist |
| `CWMS_OFFICE` | Office written into profiles and used in file names | yes |
| `APPLICATION_NAME` | `cwbi-app` tag this image serves, e.g. `compproc` | yes |
| `DATABASE_TYPE` | `EditDatabaseType` in the profile | yes |
| `DATABASE_URL` | `EditDatabaseLocation` in the profile | yes |
| `DATABASE_DRIVER` | `jdbcDriverClass` in the profile | yes |
| `DATATYPE_STANDARD` | `SiteNameTypePreference` and `dataTypeStdPreference` | yes |
| `DB_AUTH` | `dbAuthFile` in the profile | no, defaults to `env-auth-source:username=DATABASE_USERNAME,password=DATABASE_PASSWORD` |
| `KEYGENERATOR` | available to templates as `.Env.KeyGenerator` | no |
| `RESTART_DELAY_SECONDS` | delay before the first restart of an application that exited | no, defaults to `5` |
| `MAX_RESTART_ATTEMPTS` | how many times an application that keeps failing is restarted | no, defaults to `10`, `0` never restarts |

## Restarting applications

Every application that exits is started again, whatever its exit status was:
these are long running daemons, so one that finishes on its own has finished
too early. What happens next is the restart policy, reported at startup:

```
Restart policy: first restart after 5s, up to 10 in a row
```

* An application that dies is left alone for `RESTART_DELAY_SECONDS`, then the
  delay is doubled for every further failure in a row and capped at 5 minutes,
  so a computation application that cannot reach the database costs one java
  virtual machine every few minutes rather than one every few seconds.
* An application that has been up for 5 minutes is healthy again, so the next
  time it fails it is restarted after the normal delay rather than the capped
  one.
* An application that fails `MAX_RESTART_ATTEMPTS` times in a row is given up
  on and reported as an error. The others keep running.
* appstarter exits with a failure status when nothing is running and nothing is
  coming back, which is what tells the container runtime to replace the pod.
  Setting `MAX_RESTART_ATTEMPTS=0` turns restarting off and gives the Go
  version's behaviour: the first application to exit takes the container down.

Restarts are visible in the log as they happen:

```
App SPK/SPK_Flow has died with exit status: 1
{"app":"SPK/SPK_Flow","level":"info","msg":"Restarting in 10s (restart 2 of 10)"}
```

## Output

* Application output is copied verbatim to **stdout**, the applications emit
  their own structured log records.
* appstarter's own messages go to **stderr**, timestamped
  (`2026/11/13 09:04:05 `), with lifecycle events as JSON:
  `{"app":"SPK/compproc","level":"info","msg":"Starting application"}`.
* Profiles and java options files are written into the working directory, which
  is where the Go version wrote them and where the images expect them.

## Building

```sh
cargo build --release     # target/release/appstarter
cargo test                # everything under tests/
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The container image builds this crate in the `appstarter_builder` stage of the
top level `Dockerfile` and copies the binary to `/appstarter`, which is the
entrypoint of the `apps` image.

## Layout

* `src/lib.rs` holds the behaviour, one module per job: `env`, `profile`,
  `applist`, `app`, `logging`.
* `src/main.rs` is the command line, the signal handling and the supervisor
  loop.
* `tests/` holds every test, one file per module plus `end_to_end.rs`. Nothing
  is tested from inside `src/`, which is why a handful of java format helpers
  (`build_class_path`, `write_prop_file`, `java_command`, `describe_command`,
  `prop_file_path`, `render`) are public: the tests need them, nothing else in
  the program does.

## Notes for anyone changing it

* Profiles are written by minijinja, but the template is a Go `text/template`
  file: `{{ .Env.DatabaseType }}`. Leading dots are stripped before rendering so
  existing district templates keep working, and rendering fails loudly on an
  unknown variable, the way Go did.
* `tests/data/utility.profile.golden` is the byte for byte output of the Go
  implementation for the test environment. If the rendered profile changes, that
  test tells you.
* `tests/end_to_end.rs` runs the real binary against a fake `java` on the PATH,
  so supervision, restarting, shutdown and file layout are covered without a
  database. Restart delays are set through the environment there to keep the
  tests quick.
* As PID 1 in the container this process handles SIGTERM and SIGINT and asks its
  java children to stop, giving them 20 seconds before killing them.

## Differences from the Go version

Behaviour a reviewer should know about:

* A single application that fails to start no longer takes the container down;
  the others keep running, and it is still fatal when nothing is left running.
* Failed applications are restarted, with the backoff described in
  [Restarting applications](#restarting-applications). The Go version started
  each application once and waited for the container to be replaced.
* Dead applications are pruned correctly. The Go loop removed the wrong entries
  while iterating, which could drop a running application or leave a dead one.
* The `ListCompApps` utility is started once. The Go version started it twice,
  once in the background and once to capture its output.
* Stopping the container sends SIGTERM to the java processes instead of letting
  them be killed when it goes away.
* Options and profile files are truncated before being rewritten. The Go version
  left the tail of the previous contents behind, which produced a corrupt
  `args-<OFFICE>-<app>` file whenever a shorter one was written over a longer
  one.
* The class path is sorted by file name, so it is reproducible between runs.
* Errors are reported as messages with a non-zero exit code instead of panics.
* `DB_AUTH` is not echoed into the startup summary; it is still written into the
  profiles, which is where OpenDCS reads it from.

Known limitations:

* The applications to run are read from the database at startup only. One that
  is added or retagged while the container is running is not started until the
  pod is replaced, and one that is removed from the database keeps being
  restarted.
* A restart reuses the class path built at startup, so a jar that appears in
  `DCSTOOL_USERDIR` or `DCSTOOL_HOME` afterwards only takes effect when the pod
  is replaced.
* Applications that give up are not tried again later, so an application that
  needs the database for an hour and a half takes its slot with it until the
  rest of them go and the pod is replaced.

Unchanged from the Go version:

* Grandchildren that java leaves behind are reparented to this process, which is
  PID 1, and are not reaped. Java applications normally wait for their own
  subprocesses, so this has not been a problem, but it is what a real init would
  handle.
