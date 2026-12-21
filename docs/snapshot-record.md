# Snapshot record

`blindhunk snapshot --format json` prints one `snapshot.v1` record: the exact bytes BlindHunk saw, as
digests, with no file content. The contract is `schemas/snapshot.v1.schema.json`; every field is required and a
nullable field is `T | null`. Only additive optional fields may appear after release.

## Fields

| Field | Meaning |
| --- | --- |
| `schema_version`, `classification_version`, `rename_detection` | `snapshot.v1`, `v1`, `exact_content_v1` |
| `tool_version`, `created_at` | BlindHunk version; RFC 3339 UTC, whole seconds |
| `root` | `root_id`, `root_alias` (the directory name), `worktree_id`, `kind` (`git` or `directory`) |
| `comparison` | `status` (`available` or `unavailable`) and `reason` (`not a git repository`, `git unavailable`, or `null`) |
| `selection` | `mode` (`directory` for a plain directory), `base`, `head` and `task_start_id` (all `null` for a directory) |
| `inclusion` | `untracked`, `paths` and `ignored` (always `listed_not_hashed`: ignored paths are listed, never read) |
| `identities` | `base`, `head`, `staged`, `unstaged`: `null` or one 64-hex identity for each of the nine classes. A directory fills `head` only |
| `entries` | One per path, sorted by path. A directory lists every file with status `present` and `new_mode`, `new_digest`, `binary`, `class`, `incomplete`; the `old_*` fields are `null` |
| `dirty`, `ignored_paths` | Empty for a directory |
| `incomplete` | `{side, path, reason}` for every entry whose content could not be hashed |

Classes (path classification `v1`, first match wins): `policy`, `requirements`, `ci`, `environment`,
`test_fixtures`, `tests`, `docs`, `source`, `unknown`.

## Identity encoding

A file digest is the BLAKE3 hex of its raw bytes, never normalized: no line-ending conversion, no Git filter or
`eol` attribute. A repository that converts line endings through attributes therefore reports the converted files
as modified, which over-invalidates and never under-invalidates. A symlink's digest is the BLAKE3 of its link text;
its target is never opened.

A class identity is the BLAKE3 hex of `blindhunk.class.v1\0<class>\0` followed, for each file of that class sorted
by path bytes, by `<path>\0<mode>\0<digest | incomplete:<reason>>\n`. `mode` is `100644`, `100755` or `120000`. An
entry whose type is not recorded (a FIFO, socket or device, a nested repository, a non-UTF-8 name, a read error)
has `new_mode: null` and is hashed as `100644`; a `too_large` file keeps its real mode. An empty class still has
an identity. Path, mode and content therefore each change the identity of exactly the class the path belongs to.

Only the bytes are fd-protected: file bytes and link text are read through directory descriptors opened with
`O_NOFOLLOW`, but names come from a path-based listing. A directory swapped mid-walk can therefore yield unreadable
or missing entries, never bytes from outside the root.

## Incomplete content

| `incomplete` | Cause | `new_digest` |
| --- | --- | --- |
| `too_large` | The file is over 16 MiB (16 MiB exactly is read); it is not opened | `null` |
| `unreadable` | A FIFO, socket or device (never read; a file swapped for one mid-walk may be opened non-blocking and is rejected by the dev/ino check), a read or open error, or a directory nested deeper than 256 levels (not descended) | `null` |
| `nested_repository` | A subdirectory holding `.git`; it is listed once and not descended | `null` |
| `non_utf8_path` | The name is not UTF-8; invalid bytes show as `\xHH` in `path`, and a `\` is appended while the path equals another entry's, so no entry is dropped; the file is not read | `null` |

An incomplete entry still contributes `incomplete:<reason>` to its class identity, so changing a file from readable
to unreadable changes the identity.

## Root and worktree IDs

`root_id` is `BH-ROOT-` and the first 16 hex of BLAKE3 over the canonical path (symlinks resolved) of the
directory; `worktree_id` is `BH-WT-` and the same 16 hex for a directory root. Both are stable across runs.
**Moving or renaming a directory changes its canonical path and therefore both IDs**; data stored under the old ID
stays on disk and remains exportable and purgeable under that ID.

## Example

A directory holding a policy file, a README, a source file, a test and a FIFO:

```json
{
  "schema_version": "snapshot.v1",
  "tool_version": "0.1.0",
  "created_at": "2026-12-21T15:31:03Z",
  "root": {
    "root_id": "BH-ROOT-ee0a0f1ae26ab475",
    "root_alias": "proj",
    "worktree_id": "BH-WT-ee0a0f1ae26ab475",
    "kind": "directory"
  },
  "comparison": {
    "status": "unavailable",
    "reason": "not a git repository"
  },
  "selection": {
    "mode": "directory",
    "base": null,
    "head": null,
    "task_start_id": null
  },
  "inclusion": {
    "untracked": false,
    "paths": [],
    "ignored": "listed_not_hashed"
  },
  "classification_version": "v1",
  "rename_detection": "exact_content_v1",
  "identities": {
    "base": null,
    "head": {
      "policy": "b0b0f7616bc8aed0fa519e78e862c3cfbc44696173ce1424ac424fb9469f62f2",
      "requirements": "60749500b233fd022590dd94029aacb65cdb401f28dc7190882f28b6c136a572",
      "ci": "cd1150c7f37485779a53f5e95419ba27a7884a1ac4a32e678328a1c3a6676ef4",
      "environment": "c4145cd80f47a1bb75d0a87ba36e574b4aca47e956c2460ad532c97007fd3a45",
      "test_fixtures": "3756735e5d04bd477b6d0b61aed62a8fa78e6ee5ceecfcfd1147f70c21b977ff",
      "tests": "ce08bcd7ceaacbc4c3db39205cf0c81baceba72249ac2fd9bec89e80a1b3653d",
      "docs": "cad11a392887c8e087548c7e56271426b1a7c2768fda2a9256b1046f9c9993c9",
      "source": "95de74a74e375d502ca50c8350c200245d7d82832f8bb7e15ad1c79614917e66",
      "unknown": "8d82a93de13add5db65b61c110a4e446886ef7ff8bad456b922a24ec70df6213"
    },
    "staged": null,
    "unstaged": null
  },
  "entries": [
    {
      "path": ".blindhunk.toml",
      "old_path": null,
      "status": "present",
      "class": "policy",
      "old_mode": null,
      "new_mode": "100644",
      "binary": false,
      "old_digest": null,
      "new_digest": "94133dd2e529b6bcecd7ae7275fa12c4ad282f4604909039a5e44db11d2a085b",
      "generated": false,
      "incomplete": null
    },
    {
      "path": "README.md",
      "old_path": null,
      "status": "present",
      "class": "docs",
      "old_mode": null,
      "new_mode": "100644",
      "binary": false,
      "old_digest": null,
      "new_digest": "d8b7a7c5fa3d94ad0ca87d0f3e6ae17c9d831a28202beb33acf171a23bae9731",
      "generated": false,
      "incomplete": null
    },
    {
      "path": "events.pipe",
      "old_path": null,
      "status": "present",
      "class": "unknown",
      "old_mode": null,
      "new_mode": null,
      "binary": null,
      "old_digest": null,
      "new_digest": null,
      "generated": false,
      "incomplete": "unreadable"
    },
    {
      "path": "src/lib.rs",
      "old_path": null,
      "status": "present",
      "class": "source",
      "old_mode": null,
      "new_mode": "100644",
      "binary": false,
      "old_digest": null,
      "new_digest": "2ddedc565d0f15f6e0d99b8be5a5221eb67b3555ba4a906c91284420f9b7bbdb",
      "generated": false,
      "incomplete": null
    },
    {
      "path": "tests/add.rs",
      "old_path": null,
      "status": "present",
      "class": "tests",
      "old_mode": null,
      "new_mode": "100644",
      "binary": false,
      "old_digest": null,
      "new_digest": "efff4635b88f701001a21ac45bff1bda0bb454bf32d2463ea2419098422add29",
      "generated": false,
      "incomplete": null
    }
  ],
  "dirty": {
    "staged": [],
    "unstaged": [],
    "untracked": []
  },
  "ignored_paths": [],
  "incomplete": [
    {
      "side": "head",
      "path": "events.pipe",
      "reason": "unreadable"
    }
  ]
}
```
