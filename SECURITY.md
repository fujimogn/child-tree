# Security policy

## Supported versions

Only the latest release receives security fixes. Fixes are published as the
next patch release after the latest release; older versions do not receive
fixes or backports. Upgrade to the latest patch release to receive security
fixes.

## Process boundaries

child-tree signals and kills processes, so its main boundary is not to reach
processes outside the tree it holds.

- On Windows the tree is a Job Object, and only processes in that job are
  terminated. Ctrl+Break, when chosen, reaches the child's console process
  group, not the job: a process on that group and console outside the job
  receives it too. Just before sending, the tree checks that the child is
  still alive; it holds a handle to the child, so the PID that names the
  group cannot have been reused.
- On Linux with a delegated cgroup, members are signalled through pidfds, and
  a process found by PID is pinned and its start time compared before it is
  moved or signalled.
- Both Unix backends also signal the process group, and stop doing so once the
  group has been seen empty, or holding only zombies (`TreeState::Unreaped`):
  once the zombies are reaped, the group's ID may be reused, so a settled
  tree never signals again. A group ID reused between two checks is a known
  limit; see [Process groups and reused PIDs](README.md#what-each-os-guarantees) in the README.

A way to make child-tree signal, kill or adopt a process outside its tree, or
to make a held process escape without `escapes` saying so, is in scope for a
report.

## Reporting a vulnerability

Use GitHub private vulnerability reporting for suspected vulnerabilities in
child-tree. Open the
[repository's Security Advisories page](https://github.com/fujimogn/child-tree/security/advisories)
and select **Report a vulnerability**.

Include the affected version or commit, what is affected, and the potential
impact. Before sharing diagnostics, remove credentials, personal data,
private hostnames, and sensitive parts of local paths. Keep the details in the
private report while the maintainers investigate.
