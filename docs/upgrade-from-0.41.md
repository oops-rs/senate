# Upgrading from 0.41.0 on several machines

Upgrade all computers and paired apps together. **Chair authority starts
off. Once enabled, you need a backup to go back.**

## 1. Back up each computer

Keep the 0.41.0 installers for `senate`, `senated` and the apps. Finish work
and quit apps. Stop compute nodes first, then the control plane (the computer
holding the log). On each, run `senate session stop --all` and check
`senate session list` for skipped sessions. Stop manual daemons yourself.
For the standard macOS or Linux service, run these as the usual user.

```sh
senate setup service uninstall --yes
senate setup service status
```

Once stopped, save the entire Senate home in a fresh private directory
outside it. Check for `senate.toml`, `state.db` and the control plane's
`log.db` files. Stop on any error.

```sh
h=${SENATE_HOME:-"$HOME/.senate"}
b="$HOME/senate-before-041"
(umask 077
 mkdir -m 700 "$b" && tar -C "$h" -cf "$b/home.tar" . && tar -tf "$b/home.tar")
```

Keep these archives secret and retain access to the OS keychain.
Back up projects and external data directories separately.

## 2. Update and reconnect

Install matching binaries on the control plane first, then each node.
Run `senate setup service install --yes` for managed services and
`senate setup doctor` on each machine. Restart agent clients and reopen
updated apps, including phones. On the control plane check `senate machines`
and `senate setup remote devices` against your list.

An older node may still start workers outside the limit. Only enabling
runs the final compatibility check. Reconnect offline pairings, upgrade
late devices or revoke unused pairings. Resolve any other access the check
cannot verify. After enabling, older clients and nodes are refused.

## 3. What changes immediately

- Eight workers per committee can run across all machines by default.
  Existing workers continue. Chairs take no place themselves, but their
  worker starts [queue](setup.md#committee-worker-limits) with restores
  and wakes. Your direct starts bypass the queue and count toward the
  limit. Each machine's own limit still applies.
- A chair can start a worker. Its first task waits for you. Approval
  covers one task. Existing permits keep their terms. Unused grant and
  delegation slots are lost. Old `[delegation]` settings are ignored.
  You can only list or revoke old personal grants with `senate personal view`
  and `senate personal revoke ID` on the control plane.
- Proxies approve nothing. `senate handover` takes no new goals. For past
  results use `senate handover-result --name NAME --key KEY` on the original machine.

## 4. Optional one-time confirmation

As the human Speaker on the control plane, preview committees, chairs,
active secretaries and Joint agreements with `senate desk chairs`.
Run `senate desk chairs --enable` and type `yes` to confirm **all** explicit
chairs marked **will appoint** together. Complete any presence check.
First arrivals only coordinate. Check skipped chairs. Repeat the command
to resume an unfinished list.

The Speaker appoints secretaries for named committees. The Speaker or a
secretary of the committee appoints its chair. Secretaries work through
those chairs.
An appointed chair decides on requests from another committee in two cases:
its secretary also manages that committee, and the secretary or that
committee's appointed chair asks. Or a Joint covers the request. A Joint for
all members also lets workers ask and name a seat. Everything else between
committees goes to the Speaker. Appointed chairs
start workers, assign tasks and answer eligible prompts for their committee's
workers started under an appointment. Workers get only assigned tasks.
Removal or replacement ends the chair's authority and its term's permits.

## Going back

**Never enabled?** Finish or cancel queued starts and finish pending
follow-ups. 0.41.0 cannot resume the queue and may revive proxies and
unused grants. Revoke unwanted grants before stopping everything as above.
Senate 0.48 is the last version that can remove a proxy: remove unwanted
ones there with `senate desk secretary desk revoke-proxy NAME`, or restore
the backups as below. Keep the current homes.

**Ever enabled?** 0.41.0 can start without warning and treat authorized
work as waiting for you. Stop everything. Restore each computer's own
backup before starting 0.41.0. This rewinds permissions too. Later Senate
changes remain in the saved `after` directory.

```sh
h=${SENATE_HOME:-"$HOME/.senate"}
b="$HOME/senate-before-041"
tar -tf "$b/home.tar" >/dev/null && test ! -e "$b/after" &&
mv "$h" "$b/after" &&
mkdir -m 700 "$h" && tar -C "$h" -xf "$b/home.tar"
```

In either case, reinstall the saved binaries and apps. Start the control
plane first, then nodes, using `senate setup service install --yes` for
managed services. Check permissions and pairings before resuming.
