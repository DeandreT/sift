---
name: Release qualification
about: Record the evidence and publication decision for one candidate
title: 'Qualify Sift v'
---

Follow [Release validation](https://github.com/DeandreT/sift/blob/main/docs/release-validation.md) and [Releasing Sift](https://github.com/DeandreT/sift/blob/main/docs/releasing.md). Omit secrets. Link results, not just checkmarks.

- Owner, version, channel (non-latest preview or stable), scope since last public release:
- Approved policy SHA on main, candidate SHA, annotated tag, draft ID and link:
- For an existing unpublished candidate, review of unchanged identity, bundled guidance and applicability of current policy:

### Both channels

- [ ] Clean reviewed revision, Windows and Ubuntu CI including all shards, PR checks and all applicable project checks
- [ ] Packaged desktop, broker/Floci and browser checks (for supplemental PR evidence record tested SHA, reviewed head, candidate SHA and identical full Git tree ID)
- [ ] Branch packaging rehearsal and tagged release workflow, both platforms
- [ ] Exact draft asset IDs and hashes, manifests and members, standalone matches, checksums, Cosign and provenance for all four downloads
- [ ] Both native signed draft jobs and matching draft and process receipts, including Linux Floci
- [ ] Original packaged and draft notes identical before any disclosure

### Required for stable, optional for non-latest previews

Leave incomplete checks unchecked. Beside each, record evidence or the outstanding scope and reason. Include desktop OS, session and archive digest.

- [ ] Interactive Windows 11:
- [ ] Interactive Ubuntu desktop:
- [ ] Live SAS with mutation, Windows:
- [ ] Live SAS with mutation, Ubuntu:
- [ ] Separate live Entra management and messaging with mutation:

### Decision

- [ ] Blockers and material failures resolved, affected checks rerun (links):
- [ ] Notes, installation, support and compatibility reviewed; additional stable 1.0 gates if applicable:
- [ ] Preview: exact reviewed disclosure recorded here and verified in GitHub notes, pre-release enabled and latest disabled
- [ ] Stable: full desktop and live results above, fresh stable candidate and stable notes verified
- [ ] Explicit maintainer approval for this candidate and channel (record decision and link):
- [ ] Public URL, channel, notes and download verification; forward-port and follow-up links:
