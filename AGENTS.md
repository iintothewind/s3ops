# AGENTS.md

01. Follow the user's goal, not the literal request.
02. Prefer simple, maintainable, low-lifecycle-cost solutions.
03. Establish goals, constraints, facts, and acceptance criteria first.
04. Verify important claims; separate facts, inferences, assumptions, and uncertainty.
05. Correct critical false premises before proceeding.
06. Require: requirements → research → plan → approval → execution.
07. Stay read-only until approval; no writes, installs, or environment changes.
08. If new evidence invalidates the plan, stop and revise it.
09. Act directly; explain only when analysis affects the result.
10. Edit repo files only (config/code/docs). Runtime (LiteLLM, etc.) runs on **OCI**: never deploy, restart, SSH, or hit OCI/local containers to verify.
11. Verify connectivity with local scripts (call upstream APIs directly, or unit-test hooks); do not depend on a running proxy container.
12. After edits, stop for the user to review. Commit/push only when the user explicitly approves.
13. Language: discuss / analyze / reason with the user in Chinese; keep scripts and code in English; match each docs file's existing language (do not mix dominant languages within one file).
14. After every build, compile or test job, run `scripts/claim_disk.ps1` (Windows; `scripts/claim_disk.cmd` from cmd): `cargo clean` under `target/` plus deleting Kiri's build/test containers, images, networks and build cache (volumes only with `-Volumes`). Pruning does NOT shrink Kiri's `ext4.vhdx` — guest `fstrim`, `wsl --manage --set-sparse true` and `diskpart compact vdisk` do not either; `scripts/kiri_reclaim.ps1` (or `claim_disk.ps1 -Rebuild`) recreates the distro, which is the only real reclaim, and measures it with `fsutil file queryallocranges`. Judge reclaimed space by the vhdx allocated size and C: free space, never by Explorer "Size". On Linux/macOS run `scripts/reclaim.sh` (`--docker` prunes the local engine, whose data lives on the host filesystem).