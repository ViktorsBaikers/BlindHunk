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
| `selection` | `mode`, `base`, `head` and `task_start_id`; a plain directory has mode `directory` and `null` for the rest |
| `inclusion` | `untracked`, `paths` (the normalized `--paths`) and `ignored` (always `listed_not_hashed`: ignored paths are listed, never read) |
| `identities` | `base`, `head`, `staged`, `unstaged`: `null` or one 64-hex identity for each of the nine classes. A directory fills `head` only; see [Git records](#git-records) |
| `entries` | One per path, sorted by path. A Git record lists changed paths only. A directory lists every file with status `present` and `new_mode`, `new_digest`, `binary`, `class`, `incomplete`; the `old_*` fields are `null` |
| `dirty`, `ignored_paths` | Empty for a directory; see [Git records](#git-records) |
| `incomplete` | `{side, path, reason}` for every listed entry whose content could not be hashed or stands for unread bytes |

Classes (path classification `v1`, first match wins): `policy`, `requirements`, `ci`, `environment`,
`test_fixtures`, `tests`, `docs`, `source`, `unknown`.

## Identity encoding

A file digest is the BLAKE3 hex of its raw bytes, never normalized: no line-ending conversion, no Git filter or
`eol` attribute. A repository that converts line endings through attributes therefore reports the converted files
as modified, which over-invalidates and never under-invalidates. A symlink's digest is the BLAKE3 of its link text;
its target is never opened.

A class identity is the BLAKE3 hex of `blindhunk.class.v1\0<class>\0` followed, for each file of that class sorted
by path bytes, by `<path>\0<mode>\0<digest | incomplete:<reason>[:<object id>]>\n`. `mode` is `100644`, `100755`,
`120000` or, for a submodule, `160000`. The object ID is added when the content is incomplete and Git named the object
(a submodule, or a too large or missing blob, in a commit or the index). In a directory record, an
entry whose type is not recorded (a FIFO, socket or device, a nested repository, a non-UTF-8 name, a read error)
has `new_mode: null` and is hashed as `100644`; a `too_large` file keeps its real mode. An empty class still has
an identity. Path, mode and content therefore each change the identity of exactly the class the path belongs to.

Only the bytes are fd-protected: file bytes and link text are read through directory descriptors opened with
`O_NOFOLLOW`, but names come from a path-based listing. A directory swapped mid-walk can therefore yield unreadable
or missing entries, never bytes from outside the root.

## Git records

`selection.mode` says what was compared. `base` and `head` are `{spec, commit}` or `null`.

| `mode` | Base | Compared with |
| --- | --- | --- |
| `worktree` | HEAD, or `--base` | The tracked files on disk |
| `staged` | HEAD, or `--base` | The index |
| `revisions` | `--base` | `--head` |
| `merge_base` | The merge base (`spec` is `merge-base(A,B)`) | `--head`, or the files on disk |
| `commit` | The first parent of `--commit`; `null` for a root commit | `--commit` |
| `task_start` | The captured work tree; `base` is `null` | The files on disk |

`head` is `null` when the compared side is the index or the work tree. `task_start_id` is set for `task_start` mode and
after `--capture-task-start`. `base` is also `null` on a branch with no commit yet: HEAD counts as unborn only when the
branch it names does not exist, or when a part of its name is already a ref (`main` for `main/x`) and no ref of its own
name is listed. A branch ref that is damaged, or that names a missing or unreadable commit, is refused with
`invalid_revision`, with git's message when it gave one. A time-out, a git killed by a signal, or one that cannot be run
or understood is `git_failed`.

`entries` lists the changed paths only, with status `added`, `modified`, `deleted`, `renamed`, `copied` or
`type_changed`. `old_path` is set for `renamed` and `copied`; `old_mode` and `old_digest` describe the base, `new_mode`
and `new_digest` the compared side. `generated` is the `linguist-generated` attribute. `--paths` filters both sides and
keeps their LFS and generated marks. A task start stores both marks, so a base read from it has them; a capture made
without them still loads.

A file flagged skip-worktree is read from disk when it is there; its index entry counts only when it is absent. Parents
are as git reads them from the commits themselves: grafts, replace refs and the commit graph are ignored, and `--commit`
takes git's `<commit>^1` with no shallow boundary. That first parent, the only one checked, must be a commit itself: a
tag, a tree or a missing object is `git_failed`. A tree or an index that holds one path twice is `git_failed`.
`core.ignoreCase=false` is used when the file system of the work tree tells case apart, whatever the config says.

A revision that starts with `^` or holds a `:` outside the braces of `@{…}` and `^{…}` (`<rev>:<path>`, `:path`,
`:/text`) is `invalid_revision` in every clone, and git is not asked; a `:` after any other `{` counts as outside, because
git versions differ there. Git resolves every other one with the repository's configuration and
`core.disambiguate=committish`, never with the user's global configuration (`@{push}`, short IDs). A revision that
resolves is asked about once more, with `core.warnAmbiguousRefs=true`: whatever git then writes to stderr makes it
`invalid_revision`, with git's words. That covers a name that is both a tag and a branch (the full ref name works) and a
date before the start of the reflog (only a commit ID does); a short hex name that is also the start of an object ID, and
`HEAD@{<n>}` after a branch rename, can be refused too. Only a full object ID alone is not asked about. An entry past the
reflog with a parent suffix (`HEAD@{99}^`, `HEAD@{99}~1`) is `git_failed`, in a shallow clone too. Git gets the caller's
character type (`LC_CTYPE`, from `LC_ALL`, `LC_CTYPE` or `LANG`, found through `LOCPATH` or `LOCALE_ARCHIVE`), so
`^{/text}` matches as in the shell, and `TZ` with `TZDIR` (`<ref>@{<date>}`). `LC_MESSAGES` is `C`, and `HOME` is not
passed, so a `~/` path that git reads from the repository's configuration (`include.path`, `core.excludesFile`) makes it
fail, and an `includeIf` condition with one does not match: write the whole path.

In a shallow clone, these are refused with `shallow_history`: a first parent that does not resolve to a commit, held or
not; any revision that does not resolve (the forms above excepted); a revision that searches history (`^{/text}`); a
missing merge base; and a merge base that is neither of the two compared commits and has a shallow boundary above it,
where a better one could be hidden (this may refuse an answer that is right).

`identities.base` and `identities.head` cover every file of the base and of the compared side, changed or not, within
`--paths`. `staged` (the index) and `unstaged` (the files on disk) are filled unless the selection uses `--base`,
`--commit` or `--task-start`.

`dirty.staged` lists paths that differ between HEAD and the index, `dirty.unstaged` between the index and the files on
disk (untracked files count when `inclusion.untracked` is true), and `dirty.untracked` the untracked files that are not
ignored. `ignored_paths` lists ignored paths; a wholly ignored directory shows as `dir/`. `--paths` does not filter
`dirty` or `ignored_paths`.

## Incomplete content

| `incomplete` | Cause | `new_digest` |
| --- | --- | --- |
| `lfs_pointer` | The content is a Git LFS pointer; the object it names is not read | Of the pointer |
| `submodule` | A submodule; its own files and HEAD are not read, so on disk it is always reported modified | `null` |
| `nested_repository` | A directory holding `.git` (in a Git record, an untracked one); it is listed once and not descended | `null` |
| `unreadable` | A FIFO, socket or device (never read; a file swapped for one mid-walk may be opened non-blocking and is rejected by the dev/ino check), a read or open error, or a directory nested deeper than 256 levels (not descended) | `null` |
| `too_large` | The file or blob is over 16 MiB (16 MiB exactly is read); it is not read | `null` |
| `missing_object` | Git names a blob that the repository does not hold (nothing is fetched) | `null` |
| `non_utf8_path` | The name is not UTF-8; invalid bytes show as `\xHH` in `path`, and a `\` is appended while the path equals another entry's, so no entry is dropped. A file on disk is not read | `null` on disk; the blob's in a commit or the index |
| `unmerged` | A conflicted path, on the index side | `null` |

An entry whose content has no digest still contributes `incomplete:<reason>` to its class identity, so changing a file
from readable to unreadable changes the identity.

## Root and worktree IDs

`root_id` is `BH-ROOT-` and the first 16 hex of BLAKE3 over a canonical path (symlinks resolved); `worktree_id` is
`BH-WT-` and the same for another. A plain directory uses its own path for both. A Git record uses the Git common
directory for `root_id`, so linked worktrees share it, and the top level of the work tree for `worktree_id` and
`root_alias`. The top level is the nearest directory at or above the requested one, on the same file system, that has a
`.git` entry (an empty `.git` directory is skipped, as Git skips it). A request is refused when the directory it
resolves to (`..` and links as the system resolves them) lies in a `.git` directory, or in or below what a `.git` of the
path as given really is (a link or a mount), with no work tree in between. A link that leads out of a `.git` is a normal
request. Git, with its ownership check, must report the same directory, and is
then told both paths. An entry that Git does not accept as a work tree (a missing or damaged `HEAD` file, no `objects`
or `refs`, `core.bare`, a `.git` file whose target is gone), one that cannot be read, a symbolic link to a `.git` file
and a `core.worktree` that points elsewhere are refused
with `git_failed`. Both IDs are stable across runs.
**Moving or renaming a directory or repository changes the paths and therefore the IDs**; data stored under the old ID
stays on disk and remains exportable and purgeable under that ID. Moving only a linked worktree changes its
`worktree_id`.

## Accepted limits

- A `.git` file or a `commondir` file may name a repository elsewhere, because linked worktrees and separate git
  directories work that way: the base side and the root ID then come from that repository, while the files still come
  from the requested tree. Alternates supply objects only.
- Symbolic links inside `.git`, or a `.git` that is a link to a directory, may name a repository elsewhere, as `.git`
  files do.
- A bare hub (`.git` naming a bare repository) is refused at the hub and works in its worktrees.
- A `.git` that is unreadable, or holds something that is no repository, refuses the plain directories below it.
- A bare repository inside a work tree is seen as part of that work tree.
- A URL login is redacted only in the [texts listed here](execution.md#redaction-and-untrusted-data), and only as
  `scheme://user[:password]@` with no raw `/` or space before the `@` (in a URL such characters have to be
  percent-encoded). Any other form stays as it is, for example `//user@host`, escaped slashes (`https:\/\/user@host`)
  and a login whose `://` or `@` was cut off. Error messages that quote an argument, and failure messages, show a login
  as it is. The cache check also recognises `//user@host`, escaped slashes and marked cuts (`...`, `…`, `[N chars]`),
  and then does not store the result.
- `:/text` does not resolve; use `^{/text}`.
- Git resolves a revision by its own rules (`git help revisions`) and often says nothing when another commit may be
  meant; only a full commit ID always names the same commit. The record and the text output show the commits compared,
  with `--merge-base` the merge base instead of the commit named as base. Examples: an abbreviated ID in a clone that
  lacks the meant commit, a shallow one above all (there a name can also be a branch although the full clone has a tag
  of that name too); a pushed tag that looks like an abbreviated ID or `git describe` output; `<text>-g<hex>` (read as
  that ID whatever the text names); `<ref>@{<date>}` without a time (the current time of day is used), with slashes
  (month or day first depends on the date) or only partly readable (`main@{2026-12-32}`), so write
  `main@{2026-12-20 23:59}`; `@{-1}` (what the last checkout left: a branch name as it is now, or the commit of a
  detached HEAD); `FETCH_HEAD` after a fetch of several refs; the first of several best merge bases; `^{/text}` (the
  youngest match, whoever wrote it).
- A relative `LOCPATH`, `LOCALE_ARCHIVE` or `TZDIR` is looked up from the top of the work tree, not from the caller's
  directory.
- A `blindhunk` that is killed outright does not end a git it started; that git ends by itself unless a file of the
  repository blocks it.
- Started from inside a linked `.git` directory without a path that shows it, or given a path that reaches into one
  through another link, the request is a plain directory or the work tree around it: the system reports only the link's
  target.
- An unaccepted `.git` at or above the current directory refuses every request made from there.
- Each `git` run may take up to 120 s, and one command makes several.
- With a forced tag refspec any fetch, the suggested ones included, overwrites local tags.
- An object stored under a false ID is believed, as by Git itself.
- A branch that Git itself reports as missing after damage (an emptied `packed-refs`, a symbolic branch that points at
  a missing one) reads as unborn.
- `generated` follows every attribute source Git reads, `.git/info/attributes` included.
- A path added with `git add -N` is an empty file in the index.
- The store itself holds plain digests in owner-only files; only exports re-key them.
- A capture that stores LFS or generated marks cannot be read by an older build.
- With a split index, git refreshes the modification time of `.git/sharedindex.*` when it reads the index; the bytes
  stay the same.
- An installed package edited without a version change is not noticed by the cache.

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
