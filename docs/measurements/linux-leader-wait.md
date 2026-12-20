# Linux leader exit: waking std and Tokio tree waits

Measured on 2026-12-20 on Linux x86-64 with Rust 1.100.1 and release builds.
The machine was shared and the one-minute load average fell from 19.35 to
17.81 during the runs. There was no CPU pinning.

A is `9cd6448`. B is `082fa03`, which adds the std and Tokio exit waits.
Each sample starts one child in the process-group backend, waits for its
ready line, closes its stdin, then calls `Tree::wait_empty`. The child waits
35 ms after stdin closes before exiting. Each wall-time run uses 32 samples,
first two A repeats and then three A/B pairs. Times include the child's
35 ms delay.

| API | Run | A p50 (µs) | A p90 (µs) | B p50 (µs) | B p90 (µs) |
| --- | --- | ---: | ---: | ---: | ---: |
| std | A/A 1 | 43725 | 43863 | | |
| std | A/A 2 | 43679 | 43840 | | |
| std | Pair 1 | 43713 | 43888 | 35396 | 35464 |
| std | Pair 2 | 43624 | 43689 | 35353 | 35420 |
| std | Pair 3 | 43707 | 45367 | 35528 | 36459 |
| Tokio | A/A 1 | 44516 | 45531 | | |
| Tokio | A/A 2 | 43492 | 45414 | | |
| Tokio | Pair 1 | 44359 | 45772 | 35925 | 36894 |
| Tokio | Pair 2 | 44912 | 47751 | 36106 | 37974 |
| Tokio | Pair 3 | 44851 | 46901 | 35941 | 36725 |

A separate 12-sample run per version and API counted the parent's syscalls
with `strace -c`. The std path traded 121 `clock_nanosleep` calls for 12
`pidfd_open` and 12 `ppoll` calls. Its `wait4` calls fell from 133 to 24.
Tokio's `wait4` calls fell from 120 to 24 and `epoll_wait` from 218 to 43.
The runs use one child and no descendants, so these figures describe waking
on the leader, with no remaining group to poll.
