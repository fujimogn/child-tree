# Linux cgroup spawn: instructions before and after 0.1.1

Measured on 2026-12-19. One program spawns `true` as a tree with
`CgroupPolicy::Auto` and closes it, 200 times, inside a delegated systemd
scope. `perf stat --no-inherit -e instructions:u,instructions:k` counts the
program's own instructions in user and kernel mode; the children are not
counted. Each version ran 3 times per condition, in the order A, B1, B2,
repeated 3 times. More processes on the machine were added as idle `sleep`
processes in another unit.

- A: 0.1.0 (`/proc` is scanned on every spawn).
- B1: A with the search narrowed to the owner's cgroup and the tree's.
- B2: B1 with the stat reads batched, the owner's start time read once and
  `close` woken by the leader's exit. This is 0.1.1.

Machine: AMD Ryzen 9 9955HX (KVM guest, 32 vCPU), Linux 7.3.6, Rust 1.100.1,
release build, no CPU pinning, ordinary load (load average 1.8 to 2.4).

Wall times are the medians within each run of 200, in microseconds. `close`
includes waiting for `true` to exit, so it rises when `spawn` gets faster.

| Processes | Version | Run | instructions:u | instructions:k | spawn p50 (µs) | close p50 (µs) |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 537 | A | 1 | 624741397 | 2499406698 | 2372.7 | 59.4 |
| 537 | A | 2 | 632255205 | 2532090772 | 2391.2 | 60.2 |
| 537 | A | 3 | 633826351 | 2538620817 | 2250.7 | 56.1 |
| 537 | B1 | 1 | 12698653 | 104412352 | 364.7 | 208.9 |
| 537 | B1 | 2 | 12715927 | 103980727 | 348.5 | 203.5 |
| 537 | B1 | 3 | 12714922 | 104333237 | 354.2 | 205.6 |
| 537 | B2 | 1 | 10812550 | 100484407 | 351.3 | 137.0 |
| 537 | B2 | 2 | 10802953 | 99979932 | 347.4 | 134.8 |
| 537 | B2 | 3 | 10790164 | 100199742 | 358.0 | 141.2 |
| 1548 | A | 1 | 2054461442 | 7241155059 | 8600.8 | 96.2 |
| 1548 | A | 2 | 2055591008 | 7238511186 | 6723.9 | 81.5 |
| 1548 | A | 3 | 2059642938 | 7242291359 | 7195.9 | 82.4 |
| 1548 | B1 | 1 | 12720088 | 104369338 | 353.1 | 205.2 |
| 1548 | B1 | 2 | 12699889 | 104614377 | 352.4 | 202.4 |
| 1548 | B1 | 3 | 12721226 | 104382078 | 359.4 | 204.5 |
| 1548 | B2 | 1 | 10704952 | 100212879 | 341.3 | 132.9 |
| 1548 | B2 | 2 | 10805377 | 100386361 | 347.3 | 133.3 |
| 1548 | B2 | 3 | 10716171 | 100456436 | 355.4 | 139.0 |
| 4555 | A | 1 | 6323482248 | 21257091896 | 31301.8 | 108.1 |
| 4555 | A | 2 | 6324677152 | 21381724921 | 31961.9 | 109.5 |
| 4555 | A | 3 | 6326348598 | 21332789996 | 32204.6 | 110.7 |
| 4555 | B1 | 1 | 12686620 | 104444432 | 377.6 | 207.1 |
| 4555 | B1 | 2 | 12722546 | 104209956 | 361.8 | 206.5 |
| 4555 | B1 | 3 | 12690436 | 104149037 | 339.9 | 201.5 |
| 4555 | B2 | 1 | 10804898 | 99912667 | 352.3 | 139.2 |
| 4555 | B2 | 2 | 10805058 | 99724859 | 342.2 | 134.4 |
| 4555 | B2 | 3 | 10768079 | 99563460 | 331.0 | 128.4 |
