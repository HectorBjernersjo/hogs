# ttop

What's eating my machine? `ttop` shows memory (RAM + swap), CPU and disk IO
grouped by tmux session, and within each session by process type. At the
bottom it shows how much the machine is waiting on memory, CPU and IO
(pressure).

```
$ ttop      # excerpt
                                   procs     total       RAM      swap       CPU        IO  █ RAM  ▓ swap

[containers]                         160    3.4 GB    3.4 GB      9 MB     28.5%  152 kB/s  ███▉
  k3s · 35 pods                      154    3.3 GB    3.3 GB         –     28.5%  152 kB/s  ███▊
  buildx_buildkit_gbandit-builder0     2     87 MB     86 MB    748 kB         –         –  ▏
  … 4 more                             4     64 MB     56 MB      8 MB      0.0%         –  ▏

_corc-sessions                        42    3.7 GB    2.7 GB   1011 MB     35.0%  283 MB/s  ███▓▎
  claude                               8    1.8 GB    1.5 GB    300 MB     10.0%         –  ██▏
  chromium                            12    1.0 GB    910 MB    128 MB     12.0%         –  █▏
  node                                 8    500 MB    168 MB    332 MB         –         –  ▌
  npm                                  8    340 MB     92 MB    248 MB         –         –  ▍
  python3                              1     12 MB     12 MB         –     13.0%  283 MB/s
  … 3 more types                       5      7 MB      3 MB      3 MB         –         –

[outside tmux]                       135    4.2 GB    2.8 GB    1.5 GB     48.0%   16 MB/s  ███▓▉
  [other IO]                                     –         –         –         –   16 MB/s
────────────────────────────────────────────────────────────────────────────────────────────────────────────────
total                                365   17.6 GB   14.6 GB    3.0 GB    260.5%  299 MB/s  █████████████████▓▓▓

                                                        used     total      free         %
RAM                                                  18.5 GB   47.0 GB   28.5 GB       39%  ████████░░░░░░░░░░░░  cache 19.5 GB · processes 13.2 GB · pressure 0%
swap zram0                                            5.5 GB   15.7 GB   10.1 GB       35%  ███████░░░░░░░░░░░░░  zram, uses 1.4 GB RAM (4.0× compressed)
swap swapfile                                            0 B   32.0 GB   32.0 GB        0%  ░░░░░░░░░░░░░░░░░░░░  disk
CPU                                                   257.9%   1200.0%    942.1%       21%  ████░░░░░░░░░░░░░░░░  processes 260.5% · 12 cores · load 3.59 42.19 68.39 · pressure 3% · sampled 1.0 s
IO                                                  299 MB/s                           13%  ███░░░░░░░░░░░░░░░░░  pressure 13% (full 11%) · sdb 88% busy · read 0 B/s · write 299 MB/s
```

- **Per tmux session**: every process is attributed to the session it was
  started from, including orphaned daemons.
- **Containers and VMs as one row each**: Docker, LXC, Kubernetes clusters
  (k3s, k3d) and qemu VMs outside tmux get their own groups.
- **Honest numbers**: memory is PSS + SwapPss, so shared memory is split
  proportionally and the totals add up. zram and zswap are shown separately.
- **IO that adds up**: disk reads and writes per second, from the processes
  you own and from the containers' cgroups. Whatever the disks did that no
  process accounts for shows up as `[other IO]`, so the total matches the disks.
- **Only what matters**: small rows and sessions are folded into "… N more";
  `--all` shows everything.

## Install

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/HectorBjernersjo/ttop/releases/latest/download/ttop-installer.sh | sh
```

The binary goes into `~/.local/bin`. Prebuilt binaries are also on
[Releases](https://github.com/HectorBjernersjo/ttop/releases), or build it yourself:

```sh
cargo install --git https://github.com/HectorBjernersjo/ttop
```

ttop reads `/proc`, so it only works on Linux.

## Usage

```sh
ttop          # sort by memory (default)
ttop --cpu    # sort by CPU
ttop --io     # sort by disk IO (read + write)
ttop --all    # show every row and session, not just the big ones
```

See [how it works](docs/how-it-works.md) for how processes are grouped and measured.
