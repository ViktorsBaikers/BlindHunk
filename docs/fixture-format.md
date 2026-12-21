# Fixture format

`blindhunk demo --fixture-dir PATH` runs a native fixture tree from disk; the bundled one lives in
`fixtures/retry/native/`. The tree is only ever read. It must be real files and directories: no symlinks or
special files, at most 256 entries, 1 MiB per file and 8 MiB in total.

## Layout

```text
fixture.toml                           manifest
requirements.toml                      requirements and their cases
expected.toml                          expected matrix, stage results (read only to compare)
contracts/<id>.toml                    one contract per file, listed in the manifest
production/{base,candidate,corrected}/<source file>   the three versions of the function (.bhx)
suites/{old,candidate,restored}/<suite file>          the three test suites (.bhxt)
variants/<name>/...                    optional overlay files a variant swaps in
```

`fixture.toml`:

```toml
function = "retries"
source_path = "src/retries.bhx"      # only the file name is used: production/<version>/retries.bhx
suite_path = "tests/retries.bhxt"    # suites/<suite>/retries.bhxt
input_domain = "nonnegative integer or null"
probe_inputs = ["null", "0", "1", "2", "4", "5", "9"]   # JSON literals, TOML has no null
contracts = ["contracts/retry-preserve-zero.toml"]

[variants.mixed-block]               # `--variant mixed-block`
candidate = "variants/mixed-block/production/candidate/retries.bhx"

[variants.removed-contract]
contracts = []
```

A contract is a requirement with cases the function must satisfy:

```toml
id = "retry-preserve-zero"
text = "Explicit zero continues to disable retries."

[[cases]]
case_id = "retry-zero"
args = [0]
expect = 0
```

## `.bhx` production source

A `.bhx` file defines one function. Blank lines and lines starting with `#` are ignored. Line 1 is
`fn NAME(PARAM)` with the manifest's function name. Each later line is `let NAME = EXPR` or the final
returned `EXPR`; nothing may follow the returned expression.

```bhx
fn retries(value)
let count = if value == null then 3 else value
count
```

Values are integers, `true`, `false` and `null`. Expressions use `+`, `-`, the comparisons `==`, `!=`, `<`,
`<=`, `>` and `>=`, `and`, `or`, parentheses, `if COND then A else B` and calls to the built-ins. Evaluation is
bounded (10 000 steps, call depth 64) and a budget overrun is reported as a timeout, not a pass.

```bhx
fn retries(value)
let capped = if value == null then 3 else value
if capped > 5 then 5 else capped
```

## `.bhxt` suites

A `.bhxt` file holds one test per line (at most 256): `test NAME: EXPR`, where `EXPR` must evaluate to a
boolean and calls the function under test. A comparison reports both sides when it fails; any other false
assertion reports none.

```bhxt
test test_none: retries(null) == 3
test test_zero: retries(0) == 0
test test_range: retries(2) >= 1 and retries(2) < 3
```

A suite with no tests, a syntax error or a type error is inconclusive, never a pass.
