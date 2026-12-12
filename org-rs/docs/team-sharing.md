# Share a solved workflow and ask a team

Use `pod-org-host` as an Org client or run the member commands through
`pod-admin` on an enrolled Rust Host. With `pod-org-host` on PATH, the same
Org commands are also available through `scripts/pod-ctl`. Every example supports `--json` for
one JSON object on stdout and a nonzero exit code on failure. Use the Org
client with `POD_ORG_URL` and a signed-in member's access token in
`POD_ORG_TOKEN`. Set these through a trusted credential provider. The client
requires HTTPS except on loopback and refuses redirects. The offline
redaction preview reads neither setting.

## Submit one workflow

Make a new file containing just the reusable steps from a solved conversation.
Replace identities, addresses, workspace paths, account identifiers and live
examples with roles and placeholders. Review the exact scope and text before
sending it. A candidate may be plain Markdown or a complete SKILL.md file.

```md
---
name: check-release
description: Check a build before publishing
---
1. Verify that the build matches the reviewed revision.
2. Record the result in the release log.
```

```sh
pod-org-host skill-draft redact --file SKILL.md --json
pod-org-host skill-draft --scope group:ops --name check-release --file SKILL.md --consent --json
pod-org-host skill-draft list --json
```

`--file -` accepts stdin. Plain Markdown gets a name and description header
using `--description` or the slug in words. Supplied front matter must use
only scalar name and description fields with matching values. Use a lowercase
ASCII slug starting with a letter, up to 64 characters with digits and single
hyphens. Version defaults to `1.0.0`. The complete file must fit in 64 KiB.

The client checks the draft before opening a connection. The server checks
again before storage and on approval. The scanner masks recognized values
for offline preview. It rejects suspect names, addresses, telephone numbers,
account and personal identifiers, local paths, URLs, secret assignments,
private keys, bearer and internal tokens, opaque values and hidden characters.
A match is a refusal. Review and resubmit a clean candidate. The scanner is
conservative and can flag ordinary title case or numbers. It cannot identify
every person, confidential fact, language or encoding. The author and reviewer
must read the whole document, including any instructions it contains.

## Review and receive

```sh
pod-org-host skill-draft list --json
pod-org-host skill-draft approve "$PROPOSAL_ID" --json
# Or reject a pending draft
pod-org-host skill-draft reject "$PROPOSAL_ID" --json
```

- `personal` is a private queue on the Org service. Only the proposer can
  see and approve it. Approval opts that member into their own signed skill.
  Keep material that may never leave the local machine out of this queue.
- `group:ops` requires membership. A designated group administrator, an Org
  administrator or an Org owner reviews the proposed workflow.
- `org` is for all internal members. Only an Org administrator or owner can
  review it. Only an Org owner may self-review shared proposals.
- These actions require an active signed-in device. Guests, runners and Host
  credentials cannot submit or review. Pending drafts stay out of all bundles.

The author can withdraw a pending submission with
`pod-org-host skill-draft withdraw "$PROPOSAL_ID" --json`. This clears
the text in the queue and leaves a withdrawal receipt. If approval has
already committed, withdrawal returns 409. Contact the maintainer to
remove a published version.

Approval inserts an enabled, approved skill, updates the queue and revision,
and appends audit records in one SQLite transaction. A conflict or failed
audit write rolls back the entire change. A review cannot change the text
or audience. An existing enabled skill of the same name in that scope or
organization blocks publication. Use another name or disable the old version
before proposing a new version. Administrators can disable or remove promoted
skills through the existing skills API. Previously approved bytes remain
immutable. Rejection makes no bundle change.

Each member chooses the scopes to receive. For example, to receive only
promotions for the operations group, run the following as that member.

```sh
pod-org-host skill-draft subscribe --scope group:ops --json
pod-org-host skill-draft subscriptions --json
# Later
pod-org-host skill-draft unsubscribe --scope group:ops --json
```

Shared promotions default to off. Membership is checked again for both
`GET /v1/effective-catalog` and the signed `GET /v1/bundle`. Leaving a group
clears its subscription and withdraws pending proposals by the departing
member. Existing directly managed policies and mandatory skills continue to
apply. An authorized administrator may still inspect the management catalog.

An enrolled Rust Host polls the signed bundle every minute. After a successful
sync, check `GET /skills/loaded` for provenance. On Host contract 246 with
`org_skill_content`, `pod-admin skills show check-release --json` returns the
approved text and hash from that verified bundle. Opting out takes effect on
the next successful sync. No global tool folders are modified. It cannot erase
copies a member has already made.

## Register a desk

Create a standalone team artifact with `POST /v1/artifacts`, for example
`{"scope":"group:ops","title":"Release checklist","content":"Review the release log."}`.
Review the exact content in `GET /v1/artifacts/{id}` before selecting it.
An authorized group maintainer or Org administrator registers the desk.
Repeat `--source` for more approved publications.

```sh
pod-org-host front-desk register help --group ops --owner "$OWNER_USER_ID" --source "$ARTIFACT_ID" --json
pod-org-host front-desk list --json
# Run by the nominated owner
pod-org-host front-desk accept help --json
```

The owner must be an active member of that group. Omit `--owner` to take
responsibility yourself. A different owner must accept before anyone can ask.
Either the owner or a maintainer can remove the desk with
`pod-org-host front-desk remove help --json`. This revokes the desk, its
published copies and its associated requests. Re-registration never transfers
an earlier request to a new owner. Removing the owner's membership also
removes the desk.

Registration allows only explicitly selected, exact-group `text/plain` or
`text/markdown` artifacts without a room or agent origin. Private, granted,
other-group and organization-wide artifacts are ineligible. Each publication
is limited to 64 KiB, with 4 MiB total per desk. Updating or deleting a source
withdraws its copy. A curator must check that the original publication is
appropriate for the group. A person can paste private text into a public
document, so classification and human review matter.

## Ask and decide

```sh
pod-org-host front-desk ask help --question "Where is the release checklist?" --read-only --json
pod-org-host front-desk ask help --question "May I defer the release?" --escalate --json
pod-org-host front-desk status help "$APPROVAL_ID" --json
```

`--question -` accepts stdin. Normal lookup returns one matching publication
verbatim with its artifact ID, title and SHA-256, or `no_match`. The search
uses word overlap and gives titles preference for ties. It calls no model,
tool or external service. A lookup never stores the question. The search
engine is a dependency-free Rust crate without the standard library. It can
return only a reference into the approved input slice. After membership
checks, a SQLite authorizer restricts retrieval to the published copies.
It rejects writes, functions, views and reads of any other table, including
the general artifact catalog, room messages and agent turns.

Automatic routing recognizes common English requests for judgment. Use
`--escalate` for other languages or an explicit yes/no decision. Use
`--read-only` to prevent any card. If a judgment is needed in this mode,
the response is `needs_review`. When a card is created, the question and
requester identity are stored for the owner. Keep it short and free of
personal details. Repeating an identical pending question reuses the card.

On a Rust Host with contract 246 and `org_front_desk`, an authenticated
unbound agent can use `pod-admin front-desk list --json`, `ask DESK --question
TEXT [--read-only|--escalate] --json` or `status DESK APPROVAL_ID --json`.
The Host authenticates the turn, checks verified policy and uses the enrolled
member credential internally. It sends only the question and the optional
escalation preference. The Host also accepts a header-authenticated
`POST /v1/front-desk/{desk_id}/ask` with the same body as the Org route.
The Host exposes no enrollment, review or approval authority through this
command. A missing or stale credential requires a fresh verified connection.

The designated owner can tap **Approve** or **Deny** in the desktop Org
console's Pending Approvals, or use the Org CLI.

```sh
pod-org-host front-desk inbox --json
pod-org-host front-desk approve "$APPROVAL_ID" --json
# Or reject
pod-org-host front-desk reject "$APPROVAL_ID" --json
```

Only the owner's signed-in device can resolve the card. The requester can
read the outcome by ID. These judgments cannot authorize a tool call, run
code, send chat messages or grant access. No individual chat or phone
notification integration is required.

## Verify the two binaries

After building the matching Org Host, Rust Host and shim, use a local Linux
image with Python 3 and compatible libc. Run this from the repository root
on the build machine.

```sh
server-rs/tools/tests/run-team-sharing-pair org-rs/target/debug/pod-org-host server-rs/target/debug/clarp-host "$LAB_IMAGE"
```

The test container has loopback networking only and fresh temporary storage.
It verifies enrollment, actual signed skill arrival and opt-out on successive
polls, private-source exclusion, a Host query and an Org card resolved by its
owner. It makes no paid requests and needs no account credentials.
