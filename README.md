# hogs

What's eating my machine? `hogs` shows memory (RAM + swap), CPU and disk IO
grouped by tmux session, and within each session by process type. At the
bottom it shows how much the machine is waiting on memory, CPU and IO
(pressure).

```
$ hogs      # excerpt
                                        procs     total       RAM      swap       CPU        IO  █ RAM  ▓ swap
… 22 more sessions                         54    821 MB    304 MB    517 MB      5.0%   12 kB/s  ▎

[containers]                              168    3.6 GB    3.6 GB     26 MB     25.8%    2 MB/s  █▎
  k3s · 37 pods                           162    3.4 GB    3.4 GB         –     25.7%    2 MB/s  █▎
  buildx_buildkit_gbandit-builder0          2     73 MB     60 MB     13 MB         –         –
  … 4 more                                  4     94 MB     81 MB     13 MB      0.1%         –

_corc-sessions                             93    5.5 GB    2.4 GB    3.1 GB     24.0%    1 MB/s  █▉
  claude                                   17    3.2 GB    1.9 GB    1.3 GB     24.0%    1 MB/s  █▏
  node                                     18    1.2 GB     89 MB    1.1 GB         –         –  ▍
  npm                                      17    649 MB      6 MB    643 MB         –         –  ▎
  chromium                                 12    371 MB    359 MB     12 MB         –         –  ▏
  … 7 more types                           29     25 MB     13 MB     13 MB         –         –

[outside tmux]                            187    5.5 GB    2.9 GB    2.6 GB     47.0%   32 kB/s  █▉
  chrome                                   37    3.5 GB    1.7 GB    1.8 GB     26.0%   28 kB/s  █▎
  claude-desktop                            9    554 MB     99 MB    455 MB         –         –  ▎
  … 89 more types                         132    661 MB    503 MB    158 MB     13.0%         –  ▎

[VMs]                                       6   19.1 GB   19.0 GB    152 MB    499.0%         –  ██████▋
  incus gbandit-journey-v2                  1    6.0 GB    6.0 GB     50 MB    143.0%         –  ██▏
  incus gbandit-network-isolation           1    5.7 GB    5.7 GB     51 MB    251.0%         –  ██
  incus gbandit-gba-274-storage-cap         1    4.4 GB    4.3 GB     52 MB     97.0%         –  █▌
  incus gbandit-ci-3-1797692691             1    1.0 GB    1.0 GB         –      2.0%         –  ▍
  incus gbandit-ci-2-1797692708             1   1016 MB   1016 MB         –      2.0%         –  ▍
  incus gbandit-ci-1-1797692789             1   1014 MB   1014 MB         –      4.0%         –  ▍

[machine]                                       22.7 GB    7.3 GB   15.5 GB     75.7%   91 MB/s  ███▓▓▓▓▓
  [tmpfs]                                       11.2 GB    382 MB   10.8 GB         –         –  ▓▓▓▉
  [other swap]                                   4.7 GB         –    4.7 GB         –         –  ▓▋
  [zram]                                         3.4 GB    3.4 GB         –         –         –  █▎
  [kernel]                                       2.9 GB    2.9 GB         –         –         –  █
  [other RAM]                                    602 MB    602 MB         –         –         –  ▎
  [other CPU]                                         –         –         –     75.7%         –
  [other IO]                                          –         –         –         –   91 MB/s
─────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
total                                     508   57.2 GB   35.3 GB   21.9 GB    676.4%   95 MB/s  ████████████▓▓▓▓▓▓▓▓
(some processes could not be read as PSS; RSS/VmSwap used instead, may overcount shared memory)

                                                             used     total available         %
RAM                                                       35.3 GB   47.0 GB   11.6 GB       75%  ███████████████░░░░░  available = cache 10.9 GB + free 693 MB · pressure 0%
swap zram0                                                 7.8 GB    8.0 GB    166 MB       97%  ███████████████████░  zram, uses 3.4 GB RAM (2.3× compressed)
swap swapfile                                             14.1 GB   47.0 GB   32.9 GB       29%  ██████░░░░░░░░░░░░░░  disk
CPU                                                        676.4%   1200.0%    523.6%       56%  ███████████░░░░░░░░░  12 cores · load 52.33 41.32 34.34 · pressure 54% · sampled 1.0 s
IO                                                        95 MB/s                           59%  ████████████░░░░░░░░  % = time something waited for IO, everything waited 8% · nvme0n1 21% busy · read 51 MB/s · write 43 MB/s · swap 524 kB/s
```

- **Per tmux session**: every process is attributed to the session it was
  started from, including orphaned daemons.
- **Containers and VMs as one row each**: Docker, LXC, Kubernetes clusters
  (k3s, k3d) and qemu VMs outside tmux get their own groups.
- **Totals that match the machine**: memory is PSS + SwapPss, so shared
  memory is split proportionally. What no process owns gets a row under
  `[machine]`: tmpfs, zram, zswap and the kernel's own memory, plus
  `[other RAM]`, `[other swap]` and `[other CPU]` for the rest. The total row
  then matches used RAM, used swap and busy CPU at the bottom, and a big
  `[other …]` row tells you something is hiding.
- **IO that adds up**: disk reads and writes per second, from the processes
  you own and from the containers' cgroups. Whatever the disks did that no
  process accounts for shows up as `[other IO]`, so the total matches the disks.
- **Only what matters**: small rows and sessions are folded into "… N more";
  `--all` shows everything.

## Install

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/HectorBjernersjo/hogs/releases/latest/download/hogs-installer.sh | sh
```

The binary goes into `~/.local/bin`. Prebuilt binaries are also on
[Releases](https://github.com/HectorBjernersjo/hogs/releases), or build it yourself:

```sh
cargo install --git https://github.com/HectorBjernersjo/hogs
```

hogs reads `/proc`, so it only works on Linux.

## Usage

```sh
hogs          # sort by memory (default)
hogs --cpu    # sort by CPU
hogs --io     # sort by disk IO (read + write)
hogs --all    # show every row and session, not just the big ones
hogs --watch  # redraw every two seconds
sudo hogs     # exact numbers for other users' processes too (VMs, daemons)
```

See [how it works](docs/how-it-works.md) for how processes are grouped and measured.
