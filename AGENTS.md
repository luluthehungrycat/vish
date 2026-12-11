# AGENTS.md — Guidelines for AI Agents Working on vish

## Project Context

vish (VIBIX SHell) is a cross-platform shell that runs on bare-metal VIBIX and Linux.
It is part of a family of closely related projects. Understanding them is essential.

### Sibling Repositories

All paths below are relative to this repository (`vish/`).

#### `../vibix-ai-lab` — VIBIX Kernel
An x86-64 bare-metal kernel (Rust + NASM assembly). vish runs as a userspace process
on VIBIX. Key interfaces vish must conform to:

- **Syscall ABI**: `syscall` instruction (`rax` = number, `rdi/rsi/rdx` = args, return in `rax`)
- **Current syscalls**: `exit(0)`, `write(1, buf, len)`, `read(0, buf, len)`, `getpid()`, `brk(addr)`
- **Binary formats**: Flat binary (`nasm -f bin`) and ELF64
- **Memory layout**: Code at `0x2000000`, stack at `0x2002000` (4 KiB), heap at `0x2010000`
- **Process model**: Isolated processes with `fork(8)`, `exec(9, path, argv, envp)` and `waitpid(10)`. The Rust shell runs external commands through `src/vibix/process.rs`; VIBIT is PID 1 and starts vish with `PATH=/bin HOME=/`. Exit status 250/251 asks VIBIT to power off / reboot.
- **Serial console**: stdout = COM1 @ 115200 8N1. stdin = canonical tty (kernel echoes and edits lines;
  vish reads cooked lines). A read or write that blocks returns `-EAGAIN` (-11): retry it. `read` returns 0
  only at end of file (Ctrl-D, closed pipe). Pipelines and redirections use `pipe`/`open`/`dup`/`dup2`/`close`
  (`src/vibix/process.rs`); the planning logic is platform-neutral in `src/exec.rs`.
- **Files and working directory**: `/tmp` is writable (tmpfs); everything else is read-only. With a
  launcher, `cd` goes through `Launcher::chdir` (kernel `chdir` 23 + `getcwd` 27, sets `PWD`); relative
  paths in redirections and in child commands follow the kernel's working directory.
- **Terminal modes**: on a tty, `process::Terminal` puts fd 0 in raw mode (no ICANON/ECHO, ISIG kept)
  while `readline::read_line` edits the line (echo, backspace, Up/Down history), and back to cooked mode
  before running the command. Input that is not a tty is read with `read_cooked_line`.
  Switch to raw BEFORE printing the prompt: a line typed the moment the prompt appears would otherwise be
  echoed by the cooked tty and again by `read_line` (seen as a double echo in the VIBIX acceptance run).
- **Jobs and Ctrl-C**: when stdin is a terminal, `VibixLauncher::new` puts the shell in its own process
  group (setpgid 36) and makes it the terminal's foreground group (ioctl TIOCSPGRP 0x5410); a shell
  reading a pipe or file stays in its inherited group and makes no groups, and so does a terminal shell
  that is a later stage of a foreground job (`yes | vish < /dev/ttyS0`: its group is the foreground one
  and it does not lead it; leaving would strand `yes` behind a dead foreground group). A terminal shell
  that leads a pipeline (`vish > /dev/ttyS0 | yes`) looks like one started alone and does make groups:
  Ctrl-C reaches only its own jobs, and `yes` runs on until the nested shell exits, after which Ctrl-C
  ends it. If the readiness pipe (below) cannot be created, the job is not started (status 126). If the
  first stage dies before it makes the group (EOF without `getpgid(pid) == pid`), the job has no group
  yet and the next stage starts it and gets the terminal. Each pipeline is one job
  (`Launcher::begin_job`/`end_job` around `run_stages`): every stage joins the first stage's group. SIGINT is
  ignored in the shell from fork until its handoff, so a Ctrl-C in that window is dropped rather than
  killing the shell. The child inherits that, so it restores the default and joins the group before
  anything else, then closes a readiness pipe; only at its end of file does the shell make the group
  foreground (VIBIX drops a SIGINT that is pending while ignored at the next syscall entry, so the
  group must not be foreground while a member still ignores it). The shell takes the foreground back once all stages
  are reaped. A Ctrl-C that comes before a later stage is even forked misses that stage (as in any
  POSIX shell).
  Ctrl-C therefore kills every stage (status 130) and leaves the shell running. No job control
  (`&`, `fg`, `bg`, Ctrl-Z): see the VIBIX ROADMAP for why it is deferred.
- **Parameters**: `parse_line_with` expands `$NAME`, `${NAME}` and `$?` (via `exec::parameter`) outside
  single quotes while it tokenizes, so a value is never split or re-parsed. A word made only of
  expansions that expand to nothing is dropped; `""` keeps an empty argument. No `$(...)`, `$1`,
  `${X:-y}` or globbing: `${` forms other than a name are a "bad substitution" parse error (status 2).

Reference files to consult (read-only):
- `SYSCALL.md` — full syscall ABI specification
- `userspace/vibix_shell.inc` — existing interactive shell (897 lines, NASM)
- `userspace/vibix_core.inc` — I/O helpers (write_str, read_char, etc.)
- `kernel_rust/src/syscall.rs` — kernel-side syscall dispatch

#### `../gvibu-ai-lab` — GVIBU Coreutils
A Rust project implementing 58 Unix commands (echo, cat, ls, find, grep, etc.).
Relevant as a reference for command behavior and flags. Not directly linked to vish
at the code level.

#### `../vibit` — VIBIT Init System
A NASM flat binary that serves as PID 1 on VIBIX. vish will be launched by VIBIT
once the kernel supports multiprocessing. Currently VIBIT is a minimal init
(~300 lines NASM) that runs test cases and exits.

### Repository Boundaries (Critical)

**You are working in `vish/`. The sibling repos are read-only. You MUST NOT:**

1. **Edit, modify, or delete** any files in `../vibix-ai-lab/`, `../gvibu-ai-lab/`, or `../vibit/`.
2. **Create new files** in those sibling directories.
3. **Run destructive commands** (git push, git commit, rm, mv, etc.) in those directories.
4. **Copy files** from vish into any sibling repo.

**If you believe a change in a sibling repo is necessary**, do not make it yourself.
Instead, ask the user for explicit permission, describing exactly what needs to change,
which file, and why. Wait for a go-ahead.

### Reading Sibling Repos

You may freely **read** files in sibling repos to understand:
- The VIBIX syscall ABI (for the VIBIX backend)
- The existing shell code for reference (`vibix_shell.inc`)
- The GVIBU command implementations for behavior parity
- The VIBIT interface (how it will launch vish)

## Development Workflow

### Code Organization

```
src/
├── core/           # Platform-independent shell core (Rust)
│   ├── parse.rs    # Command line parsing (quotes, escapes, $NAME/${NAME}/$? expansion, pipes, redirections)
│   ├── job.rs      # Job control (foreground, background, process groups)
│   ├── builtins/   # Built-in commands (cd, export, echo, etc.)
│   ├── readline.rs # Line editing with history
│   └── exec.rs     # Command execution and dispatch
├── linux/          # Linux backend (Rust)
│   ├── sys.rs      # Linux syscall wrappers
│   └── main.rs     # Linux entry point
└── vibix/          # VIBIX backend
    ├── sys.asm     # VIBIX syscall wrappers (NASM)
    └── main.asm    # VIBIX flat binary entry point (NASM)
```

### First Principles

- Write core logic in Rust first, test on Linux, then adapt the VIBIX backend
- Use `core` library (`#![no_std]`) for VIBIX, `std` for Linux (conditional compilation)
- The VIBIX backend is NASM only where necessary (entry point, syscall stubs)
- Prefer simple, correct implementations over clever or fast ones

### Testing

- Linux: `cargo test` for unit tests, integration tests in `tests/`
- Linux: manual testing via `./target/release/vish`
- VIBIX: build flat binary → copy to `vibix-ai-lab/userspace/` (ask permission first)
- VIBIX: run via `make run` in the vibix repo (QEMU)

### Build Commands

```bash
# Linux
cargo build
cargo run
cargo test

# VIBIX (flat binary)
nasm -f bin src/vibix/main.asm -o vish.bin
```
