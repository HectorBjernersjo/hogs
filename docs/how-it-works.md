# How ttop works

- **Session:** a process belongs to the tmux session whose pane is in its
  parent chain. Orphaned daemons are caught through `TMUX_PANE` in the
  process environment.
- **Containers:** Docker, LXC and Kubernetes outside tmux are collected under
  `[containers]`, one row per container or cluster.
- **VMs:** qemu machines (Incus, LXD, libvirt or standalone) outside tmux are
  collected under `[VMs]`, one row per VM, named from `-name`. Inside a tmux
  session they show up as `qemu <name>` instead of a shared row.
- Everything else ends up in `[outside tmux]`.
- **Memory:** PSS and SwapPss from `/proc/<pid>/smaps_rollup`, so shared memory
  is counted proportionally. Processes ttop may not read (other users') fall
  back to RSS and VmSwap, which can count shared memory more than once.
- **[machine]:** memory, CPU and IO that no process owns, so the total row
  matches the summary at the bottom:
  - `[tmpfs]`: files in tmpfs mounts (`df -t tmpfs`). They live in RAM or
    swap; the RAM part is shared memory (`Shmem`) that no process maps, and
    the rest is in swap.
  - `[zram]`, `[zswap]`: the RAM the compressed swap takes.
  - `[kernel]`: slab, vmalloc, kernel stacks, page tables and per-CPU memory.
  - `[GPU]`: system RAM an amdgpu card holds (GTT). It is not in
    `/proc/meminfo`. Intel GPUs keep theirs in shmem, which is already
    counted.
  - `[interrupts]`: CPU time spent in irq and softirq, for example disk
    encryption and network.
  - `[other RAM]`: used RAM no row accounts for. If rows instead add up to
    more than is in use, a warning under the total says so.
  - `[other swap]`: swap no process or tmpfs accounts for. SwapPss and
    VmSwap only count a process's private pages, so swapped-out shared
    memory ends up here. Two known sources: a VM's RAM, which Incus creates
    as a memfd and the kernel charges to `incus.service` instead of qemu,
    and memory from services that have exited, whose swap the kernel moves
    to the parent cgroup when theirs is removed. Without root ttop cannot
    tell which VM or which service.
  - `[other CPU]`: what is left, such as processes whose parent also exited
    before the sample ended, and steal time.
- **RAM summary:** used is what the rows add up to, everything except free
  memory and the page cache no process maps. `Cached` in `/proc/meminfo`
  includes `Shmem`, which cannot be dropped, so ttop subtracts it. Available
  is that cache plus free memory.
- **CPU:** measured over one second and shown as a percentage of one core
  (400% = four full cores). A process that exits during the sample counts on
  its parent, which gets the child's time when it reaps it, so a short
  `rustc` shows up on `cargo`.
- **IO:** bytes read from and written to disk per second, over the same
  second. Processes are read from `/proc/<pid>/io`, which only works for your
  own processes. Containers use their cgroup's `io.stat`. Only physical disks
  count, since device-mapper and loop devices would count the same IO twice
  and zram is memory. A write is counted when a process dirties the page,
  even if the disk writes it later.
- **[other IO]:** what the disks did that no process accounts for: other
  users' processes, swap, filesystem metadata and writeback from a process
  that already exited.
- **Pressure:** from `/proc/pressure`, measured over the same second: the
  share of time something had to wait for memory, CPU or IO. In the IO row,
  `%` and the bar show that pressure, not how busy the disk is. "everything
  waited" is the share of time when every task was waiting.
- **Pruning:** rows under 1% of their session and sessions under 2% of the
  total are folded into "… N more". `--all` turns this off.

At the bottom there is a summary of RAM, swap, CPU and IO for the whole
machine.
