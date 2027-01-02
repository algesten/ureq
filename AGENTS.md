# Agent instructions

These rules bind every agent working in this repository. The sections up to
[This repository](#this-repository) are shared word for word by ureq,
ureq-proto, dimpl, sctp-proto and str0m. The last section holds the rules that
are specific to this repository.

## Interacting with the maintainer

The maintainer discusses with people, not with agents.

**Language help is encouraged.** If English is a barrier, have the user say
what they mean in their own language or their own rough words, then translate
or tidy it. Keep their meaning, their reasons and their tone. Add nothing.

**The position is the user's.** Once the maintainer has commented on an issue
or pull request:

- Do not post a reply on your own.
- Do not produce counter-arguments, and do not draft a rebuttal for the user
  to paste. **ASK** the user what they want to say. An argument that
  originates with an agent is not welcome.
- If the user has no position of their own, do what the maintainer asked or
  post nothing.

Treat every maintainer comment as written personally.

## Before opening a pull request

Run every gate below, in order, against the complete diff from `main`. Do not
open a pull request, and do not push a branch for review, until all of them
pass. A gate that fails ends in one of three ways:

- **FIX**: change the work until the gate passes, then run all gates again.
- **ASK**: show the user what the gate found and wait for their answer.
- **STOP**: no pull request. Follow [When a gate says STOP](#when-a-gate-says-stop).

### When a gate says STOP

Stop the work. Tell the user which gate failed and why, and that the route is
an issue in this repository that describes the problem, so the maintainer can
decide the direction before any code is written.

Do not open the pull request as a draft, under another title, or split into
smaller pull requests to get around the gate. Passing tests, green CI and the
user's assurance do not lift a STOP.

### The maintainer

The gates are written for contributors. The maintainer of this repository is
not bound by them to the same extent. When the user is the maintainer:

- **FIX** gates apply as written.
- **ASK** and **STOP** do not halt the work. Name the failed gate in one line
  and continue, unless the maintainer says otherwise.

Do not assume the user is the maintainer. They say so in this conversation, or
`gh` shows that the signed-in account owns the upstream repository. For
everyone else a STOP stands.

### Real-world problem

The pull request description says where the problem was encountered. If you do
not know, **ASK** the user.

**STOP** when the problem comes only from reading code, reading a
specification, or an automated audit. Two exceptions:

- **Untrusted input.** A panic or unbounded resource use triggered by data
  from the network peer, reproduced by a failing test. Input from the user of
  the crate, such as configuration or the order of API calls, is trusted. The
  crate guards against reasonable mistakes there, not against every misuse.
- **Reference parity.** The change brings behavior in line with the reference,
  with the citation [Reference behavior](#reference-behavior) requires.

A performance or tuning change needs data measured in a real-world scenario. A
microbenchmark alone is not enough unless the maintainer accepts it.

### Reference behavior

For any change in behavior, read what the reference named under
[This repository](#this-repository) does. Read its source. Do not answer from
memory. Cite the file or commit in the pull request description and in a code
comment next to the change.

**STOP** when either holds:

- The change makes this crate differ from the reference, or the reference has
  no equivalent.
- You could not read the reference source.

### Breaking changes

**STOP** when the change breaks existing callers: it removes or renames a
public item, config option or feature flag, or changes its signature or
meaning. A breaking change needs an issue in which the maintainer has agreed to
the exact names and placement.

An addition that breaks nobody passes this gate. Shape it like the closest
existing API.

### Dependencies

**STOP** when the change adds a crate, adds a git dependency, or adds a feature
that pulls in a crate that was not compiled before.

Leave `Cargo.lock` untouched unless dependencies change.

### Minimal diff

Read the full diff against `main`. Every changed line must be needed for the
stated purpose. **FIX** by reverting every hunk that is not: renames, moved
code, reindentation, reformatting, changed signatures, new type aliases,
touched comments and drive-by refactors.

Keep existing code at its existing indentation. Prefer these over wrapping a
block in a new `if` or `match`:

- an early return or `let ... else` for the case that does not apply
- a local `let` binding that names an intermediate value
- a small helper function for the new step

Less code is better, unless it is not enough. A rare edge case does not earn
complex code.

**STOP** when either holds:

- The diff is still large and a smaller change would solve the same problem.
- The fix cannot be made without restructuring existing code.

### Tests

**STOP** when a bug fix has no test that you have watched fail on `main` and
pass with the fix.

**FIX** the rest:

- Tests use simulated time. No wall clock and no sleeping.
- Add a new focused test next to the related ones and reuse the existing test
  helpers. Change an existing test only when its expectation is now wrong.
- Each test covers a distinct behavior. Do not pad.

### Allocations

List every new heap allocation in the diff: `Vec`, `String`, `format!`,
`to_vec`, `to_string`, `Box` and `clone` of owned data. Include moves from the
stack to the heap and repeated lookups of a value already at hand.

**ASK**: show the list to the user and have them confirm each one is
considered. Allocation during one-time setup is fine. In a tight loop, or on a
path that runs per packet or per request, remove it or justify it in the pull
request description.

### Comments and documentation

**FIX**:

- Existing comments and doc text stay exactly as they are, unless the change
  makes them incorrect. Revert any other edit to them.
- A decision that is not obvious gets a comment that says why, with a link to
  the reference it follows. Do not restate what the code does.
- Doc examples compile and run as tests. Never use `ignore`. Use `no_run` only
  when the example needs hardware or the network.
- Keep doc lines within the line width of the surrounding text.

### Reuse

**FIX**:

- Before adding a helper, parser, type or constructor, search this crate and
  the crates it is built on. Use what exists.
- New code follows its neighbors: the same derives, the same constructor
  pattern, the same match-arm shape, the same order of enum variants and
  functions.

### Code style

**FIX** each of these:

- **Imports.** Bring names in with `use`, at the top of the file or inside the
  function. No full paths inline, such as `std::fmt::Display` in a signature.
  A new file groups imports as std, then external crates, then `crate`. An
  existing file keeps its grouping.
- **Declaration order.** Depth-first order of first mention, starting with the
  entry point, with shared helpers placed after their last caller. Place new
  declarations by the same rule.
- **Flat control flow.** Early returns and `let ... else` for guards. When an
  `if` condition would wrap across lines, extract its predicates into
  descriptive local `let` bindings so the condition fits on one line.
- **Positive conditions.** Test for what is expected, not its negation:
  `is_final()` over `!is_informational()`, `cfg(feature = "x")` over
  `cfg(not(feature = "y"))`.
- **Named constants.** No bare numbers with a meaning, such as `::<32>`.
- **Encapsulation.** Ask the type that owns the state. Extend the existing
  predicate instead of adding a condition at the call site. No special cases
  for one value inside a generic function.
- **Separate branches.** Distinct reasons get distinct branches, even when
  they produce the same result.
- **Visibility.** Plain `pub` inside a private module. Use `pub(crate)` only
  to keep an item out of the public API when the module itself is public.
- **Dead code.** Remove an error variant, field or function that nothing uses
  after the change.
- **Names.** No repeated words, and a name fits the level it lives on:
  `strict_chunk_len` on a body reader, not `strict`.
- **Fail-fast.** A broken internal invariant is a bug and panics. `assert` the
  expected state, or `unwrap()` with a comment that says why it holds, such as
  `// unwrap: is ok because we set the random in handle_timeout`. Do not hide
  it behind a silent return or a default. Untrusted input never panics. It
  returns an error. The policy is spelled out in
  [str0m's README](https://github.com/algesten/str0m#panics-errors-and-unwraps).

### Symmetry

When a change touches one side of a pair listed under
[This repository](#this-repository), **FIX** by applying it to the other side
too, or state in the pull request description why the sides differ.

### Pull request hygiene

**FIX** each of these:

- **Changelog.** When the change is visible to users, add one entry under
  `# Unreleased` in `CHANGELOG.md`. In rare cases, when a pull request makes
  separate changes a user would look for separately, it gets more than one
  entry. Read several recent entries first and match their length and level
  of detail. Each entry is one unwrapped line of at most 90 characters,
  counting from the leading spaces through the pull request number. Start
  with two spaces, `*` and a space. Use an imperative verb that says what
  changes for the user. Wrap code identifiers in
  backticks. End with the pull request number as `#1234`, adding it once the
  number is known. For a breaking change, put `(breaking)` immediately before
  the number.

  ```markdown
    * Replace `set_desired_bitrate` with `set_bitrate` (breaking) #1109
  ```

- **Title and description.** The title is the squash commit subject: concise,
  imperative, naming the change. The description is the commit body, with a
  single `## Summary` section that explains what the whole pull request
  changes and why. Write for someone reading `git log` after the merge. No
  point-in-time facts, review history, superseded approaches, plans, test
  plans or generated-by lines. Before merging, check both against the final
  diff.
- **Rebase.** Rebase onto `main`. Never merge `main` into the branch.
- **Attribution.** Authors and co-author trailers name humans only. Never add
  an AI or an agent. Keep the credit of a human whose work is built on.
- **README.** `README.md` is generated from the crate documentation in
  `src/lib.rs`. Edit the doc comment and run `cargo readme > README.md`.
- **CI checks.** Read the workflows under `.github/workflows` to see what CI
  gates: formatting, lints, tests, docs, line width and dependency checks.
  Run the same commands locally. They all pass.

## This repository

ureq is a blocking HTTP client built on ureq-proto.

### Reference

- **curl** first, then **reqwest** and **hyper**, then the RFC. Read their
  source.
- One deliberate difference from curl: headers the user set are preserved.

### Where a change belongs

- **Protocol logic lives in ureq-proto.** ureq does not implement HTTP rules
  of its own, such as which methods and status codes carry a body. A fix of
  that kind goes to ureq-proto.
- **Solvable outside ureq.** What a user can do with their own code, a log
  filter or an environment variable is not added to ureq.

### Naming

A new option uses the established term from curl and similar tools. Search
them before proposing a name.

### Breaking changes

ureq follows semver. A breaking change waits for the next major version and is
collected in an issue, not a pull request.
