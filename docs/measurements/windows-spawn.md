# Windows spawn: finding the primary thread (0.1.1)

`Job::adopt` used to find the suspended child's primary thread from a snapshot
of every thread in the system (`CreateToolhelp32Snapshot`). In 0.1.1 it walks
only the child's own threads with `NtGetNextThread`. This page holds the values
behind the figure in the [0.1.1 release notes](../release/v0-1-1.md).

## Conditions

- Windows 11 VM, 8 vCPU, about 3,490 threads in the system. Rust 1.100.1,
  `x86_64-pc-windows-msvc`, release profile.
- Before: child-tree-windows with the snapshot. After: the same source with
  `NtGetNextThread`. Nothing else changed.
- Each run: 200 iterations of create a kill-on-close Job, spawn the bench
  binary itself suspended (`SPAWN_FLAGS | NEW_PROCESS_GROUP`), `Job::adopt`,
  then `Job::terminate` and `Child::wait`. Below-normal priority, one run at a
  time.
- Values per run are the p50 and p90 over the 200 iterations: wall time in
  microseconds, and cycles of the calling thread from `QueryThreadCycleTime`
  (kernel time included). Instruction counts were not taken: the VM does not
  expose the performance counters.
- Order: two runs of the old version (A/A), then three pairs, each running the
  old version first and the new one second.
- Decision fixed before the A/B runs: the main measure is the p50 cycles of
  `adopt`. The A/A relative difference was 0.47%, so the threshold was
  δ = max(1%, 10 × 0.47%) = 4.7%. The change is accepted when the new version
  is at most (1 − δ) of the old one in every pair. It was, in all three
  (−99.87% each).

## Spawn as a whole (Job, suspended spawn and adopt)

| Run | Version | p50 µs | p90 µs | p50 cycles | p90 cycles |
| --- | --- | --- | --- | --- | --- |
| A/A 1 | before | 22622.9 | 24612.7 | 53613305 | 58239788 |
| A/A 2 | before | 22371.9 | 25410.7 | 53134514 | 59706101 |
| pair 1 | before | 22852.7 | 24826.4 | 54378277 | 58713089 |
| pair 1 | after | 1738.6 | 2195.9 | 2607525 | 3315107 |
| pair 2 | before | 21608.1 | 26629.7 | 51358828 | 63022954 |
| pair 2 | after | 1643.2 | 1967.3 | 2472545 | 3028930 |
| pair 3 | before | 21216.3 | 22759.1 | 50419956 | 54065399 |
| pair 3 | after | 1626.1 | 2169.4 | 2463564 | 3243250 |

## Every section

| Run | Version | Section | p50 µs | p90 µs | p50 cycles | p90 cycles |
| --- | --- | --- | --- | --- | --- | --- |
| A/A 1 | before | job | 23.2 | 34.2 | 57385 | 84830 |
| A/A 1 | before | spawn_suspended | 2361.0 | 2857.3 | 3498739 | 4226281 |
| A/A 1 | before | adopt | 20037.9 | 21915.0 | 49658487 | 54357819 |
| A/A 1 | before | spawn_total | 22622.9 | 24612.7 | 53613305 | 58239788 |
| A/A 1 | before | terminate | 15.1 | 19.4 | 37924 | 49401 |
| A/A 1 | before | wait | 589.4 | 737.9 | 20709 | 31437 |
| A/A 2 | before | job | 25.0 | 33.2 | 61377 | 80838 |
| A/A 2 | before | spawn_suspended | 2407.9 | 2989.4 | 3609267 | 4493747 |
| A/A 2 | before | adopt | 19910.9 | 22376.1 | 49424451 | 55472581 |
| A/A 2 | before | spawn_total | 22371.9 | 25410.7 | 53134514 | 59706101 |
| A/A 2 | before | terminate | 16.6 | 20.3 | 41916 | 51397 |
| A/A 2 | before | wait | 632.7 | 769.0 | 22704 | 33183 |
| pair 1 | before | job | 23.5 | 28.6 | 58383 | 71107 |
| pair 1 | before | spawn_suspended | 2397.7 | 2746.3 | 3576584 | 4193348 |
| pair 1 | before | adopt | 20402.6 | 22110.1 | 50641512 | 54780219 |
| pair 1 | before | spawn_total | 22852.7 | 24826.4 | 54378277 | 58713089 |
| pair 1 | before | terminate | 15.6 | 19.3 | 39421 | 48902 |
| pair 1 | before | wait | 614.1 | 724.2 | 21955 | 29441 |
| pair 1 | after | job | 11.2 | 15.4 | 27445 | 38423 |
| pair 1 | after | spawn_suspended | 1692.4 | 2151.3 | 2509221 | 3189359 |
| pair 1 | after | adopt | 26.0 | 35.3 | 64122 | 83582 |
| pair 1 | after | spawn_total | 1738.6 | 2195.9 | 2607525 | 3315107 |
| pair 1 | after | terminate | 8.8 | 11.4 | 22455 | 28692 |
| pair 1 | after | wait | 353.5 | 452.7 | 13473 | 17964 |
| pair 2 | before | job | 20.8 | 31.9 | 50898 | 76596 |
| pair 2 | before | spawn_suspended | 2227.2 | 3055.5 | 3361764 | 4575331 |
| pair 2 | before | adopt | 19251.0 | 23551.4 | 47718125 | 58382002 |
| pair 2 | before | spawn_total | 21608.1 | 26629.7 | 51358828 | 63022954 |
| pair 2 | before | terminate | 14.3 | 19.7 | 36178 | 49650 |
| pair 2 | before | wait | 545.7 | 755.2 | 18963 | 32435 |
| pair 2 | after | job | 10.8 | 14.2 | 26447 | 34930 |
| pair 2 | after | spawn_suspended | 1607.9 | 1907.4 | 2376239 | 2900436 |
| pair 2 | after | adopt | 24.2 | 29.1 | 59880 | 71606 |
| pair 2 | after | spawn_total | 1643.2 | 1967.3 | 2472545 | 3028930 |
| pair 2 | after | terminate | 8.8 | 10.7 | 22455 | 26946 |
| pair 2 | after | wait | 332.6 | 402.2 | 12974 | 15219 |
| pair 3 | before | job | 18.9 | 27.4 | 47156 | 67115 |
| pair 3 | before | spawn_suspended | 2155.5 | 2526.1 | 3152432 | 3835315 |
| pair 3 | before | adopt | 18975.7 | 20272.6 | 47090382 | 50303690 |
| pair 3 | before | spawn_total | 21216.3 | 22759.1 | 50419956 | 54065399 |
| pair 3 | before | terminate | 13.3 | 16.6 | 33683 | 41916 |
| pair 3 | before | wait | 503.7 | 637.3 | 17465 | 24201 |
| pair 3 | after | job | 10.8 | 15.2 | 26696 | 37924 |
| pair 3 | after | spawn_suspended | 1588.9 | 2123.3 | 2364262 | 3102034 |
| pair 3 | after | adopt | 25.3 | 32.5 | 62375 | 78842 |
| pair 3 | after | spawn_total | 1626.1 | 2169.4 | 2463564 | 3243250 |
| pair 3 | after | terminate | 8.8 | 10.9 | 22455 | 27695 |
| pair 3 | after | wait | 344.2 | 438.1 | 13473 | 17963 |

The sections: `job` is `Job::new_kill_on_close`, `spawn_suspended` is std's
`Command::spawn` with the creation flags, `adopt` is `Job::adopt`,
`spawn_total` is the three together, and `terminate` and `wait` stop the
child. The old version is also slower in `spawn_suspended`, `terminate` and
`wait`, which it does not change; the snapshot before them is the likely cause
(not measured further).

## The latency example

`cargo run --release --example latency -- 200 <bench> sleep`, once per version
after the pairs. The example spawns through `child_tree::spawn_with`.

| Version | std spawn p50 µs | spawn p50 µs | spawn p90 µs | close p50 µs | close p90 µs |
| --- | --- | --- | --- | --- | --- |
| before | 1627 | 21271 | 22724 | 611 | 1165 |
| after | 1643 | 1590 | 1859 | 566 | 586 |

The row shows the `auto` cgroup policy, which has no effect on Windows.
