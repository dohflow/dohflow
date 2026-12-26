# EVIDENCE ONLY, never merged (personal-cfo-md8h2.28). Run after setup.sh, on a hosted runner.
# Plain foreground commands; any failure stops. Synthetic data only.
set -euo pipefail
set -C
umask 077
cd -P "$QUAL_ROOT"
W=$PWD
Q=$QUAL_OUT
E=$Q/evidence
G=$Q/generated
S=3d4632191590b8c6f55520f56b815df23550053c
export TMPDIR=$Q/tmp

# Toolchain, then the locked crates (the only step that needs the network).
export PATH="$HOME/.rustup/toolchains/1.99.0-aarch64-apple-darwin/bin:$PATH"
{ rustc -vV; cargo -V; clang --version; sw_vers; } > "$E/toolchain.txt"
grep -Fx 'release: 1.99.0' "$E/toolchain.txt"
cp "$E/toolchain.txt" "$G/toolchain.txt"
for side in capture s p; do
  cd "$W/src-$side"
  cargo fetch --locked
done

# Resolved graph and bundled engine source on each side.
for side in capture s p; do
  cd "$W/src-$side"
  if test "$side" = capture; then features=$G/features.txt; else features=$E/features-$side.txt; fi
  cargo tree --locked --offline -p finance-kernel -p db-worker --prefix none --format '{p} {f}' | sed -E 's@ \(/[^)]*\)@@g' | LC_ALL=C sort -u > "$features"
  if test "$side" = p; then
    rusqlite=0.42.0 sys=0.40.0 package=sqlcipher-src file=sqlcipher/sqlcipher.c
    want=8cd2347d18886fee4651153fabeeeffb7cec008700987dab1c00261febc4220f
  else
    rusqlite=0.40.2 sys=0.38.2 package=libsqlite3-sys file=sqlcipher/sqlite3.c
    want=ea0bf0b08f688ca5d9312b2e33e7f81b3f4ae54b5016fb062ae1f2632a30a1b9
  fi
  grep -E "^rusqlite v${rusqlite//./\\.} .*bundled-sqlcipher" "$features"
  grep -E "^libsqlite3-sys v${sys//./\\.} .*bundled-sqlcipher" "$features"
  manifest=$(cargo metadata --locked --offline --format-version 1 --filter-platform aarch64-apple-darwin | jq -er --arg name "$package" '[.packages[] | select(.name==$name)] | if length==1 then .[0].manifest_path else error("ambiguous") end')
  amalgamation=$(shasum -a 256 < "${manifest%/*}/$file" | cut -d' ' -f1)
  test "$amalgamation" = "$want"
  echo "$amalgamation  $file" > "$E/engine-$side.txt"
done

# The frozen corpus is decoded by setup.sh. Its full typed state is not in the fixtures (they drop
# SQLite's own tables and the schema listing), so S reads it again from the frozen bytes with the
# reviewed capture_state test. It must then equal the frozen state in everything but the
# toolchain binding, which describes this runner. capture_corpus is never run.
cd "$W/src-capture"
export CARGO_TARGET_DIR=$Q/target-capture
export V042_CORPUS_DIR=$Q/frozen/corpus V042_STATE=$Q/frozen/state.json V042_BINDING=$G/binding.json
overlay=$(shasum -a 256 < "$G/overlay.txt" | cut -d' ' -f1)
amalgamation=$(cut -d' ' -f1 "$E/engine-capture.txt")
grep -F "$amalgamation" docs/architecture/stack.md
jq -n --arg source "$S" --arg overlay "$overlay" --arg amalgamation "$amalgamation" --rawfile locks "$G/locks.txt" --rawfile features "$G/features.txt" --rawfile toolchain "$G/toolchain.txt" '$ARGS.named' > "$V042_BINDING"
C=(test --locked --offline -p finance-kernel -p db-worker --test v042_baseline_capture --test v042_baseline_sql -- --ignored --exact)
export V042_CORPUS_SHA256=37fcf9a9f98d7b0ac0b4bd81649b08c3db1b89cbefcdf1629ed86ae64d1b0703
cp "$V042_BINDING" "$E/binding.json"
cargo "${C[@]}" capture_state | tee "$E/capture_state.log"
grep -Fx 'test capture_state ... ok' "$E/capture_state.log"
git diff --exit-code "$S" --
shasum -a 256 -c "$G/overlay.txt"
# Equal to the frozen state.json without its binding, and to the state fixture checked in at P.
content=$(jq -S 'del(.binding)' "$V042_STATE" | shasum -a 256 | cut -d' ' -f1)
test "$content" = a19bbe6c5dbdb0521bef6866ceee82a44228b7cae9408f199b830f1393c69f59
jq -S '.states | with_entries(.value |= {tables: (.tables | with_entries(select(.key | startswith("sqlite_") | not))), user_version: .user_version})' "$V042_STATE" | cmp - "$W/src-p/crates/db-worker/tests/fixtures/sqlcipher-4.14.0-state.json"
(cd "$Q/frozen" && shasum -a 256 state.json) > "$E/state.sha256"
(cd "$Q/frozen/corpus" && shasum -a 256 -c "$E/frozen.sha256")
chmod -R a-w "$Q/frozen"

# Build each side once and record the test executables.
for side in s p; do
  cd "$W/src-$side"
  CARGO_TARGET_DIR=$Q/target-$side cargo test --locked --offline -p finance-kernel -p db-worker --test v042_qual --test v042_qual_sql --no-run --message-format=json > "$E/build-$side.json"
  jq -r 'select(.reason=="compiler-artifact" and .profile.test and .executable!=null) | .executable' "$E/build-$side.json" > "$E/executables-$side.txt"
  count=$(wc -l < "$E/executables-$side.txt")
  test "$count" -eq 2
  while IFS= read -r exe; do shasum -a 256 "$exe"; done < "$E/executables-$side.txt" > "$E/executables-$side.sha256"
done

export V042_FROZEN=$Q/frozen V042_P_DIR=$Q/p V042_S_BASELINE=$E/s-baseline.json
T=(test --locked --offline -p finance-kernel -p db-worker --test v042_qual --test v042_qual_sql -- --ignored --exact)

# S: format reference from the frozen S bytes.
cd "$W/src-s"
export CARGO_TARGET_DIR=$Q/target-s
V042_REPORT=$V042_S_BASELINE cargo "${T[@]}" s_baseline | tee "$E/s_baseline.log"
grep -Fx 'test s_baseline ... ok' "$E/s_baseline.log"
chmod a-w "$V042_S_BASELINE"

# P: the forward gate. Nothing below writes a new record unless both names passed.
cd "$W/src-p"
export CARGO_TARGET_DIR=$Q/target-p V042_READ_DIR=$Q/p-read
cargo "${T[@]}" p_forward | tee "$E/p_forward.log"
grep -Fx 'test p_forward ... ok' "$E/p_forward.log"
V042_REPORT=$E/p-forward.json cargo "${T[@]}" p_forward_sql | tee "$E/p_forward_sql.log"
grep -Fx 'test p_forward_sql ... ok' "$E/p_forward_sql.log"

# P-written outputs.
cargo "${T[@]}" p_write | tee "$E/p_write.log"
grep -Fx 'test p_write ... ok' "$E/p_write.log"
cargo "${T[@]}" p_interrupt | tee "$E/p_interrupt.log"
grep -Fx 'test p_interrupt ... ok' "$E/p_interrupt.log"
cargo "${T[@]}" p_rotate | tee "$E/p_rotate.log"
grep -Fx 'test p_rotate ... ok' "$E/p_rotate.log"
cargo "${T[@]}" read_outputs | tee "$E/read_outputs-p.log"
grep -Fx 'test read_outputs ... ok' "$E/read_outputs-p.log"
V042_REPORT=$E/p-report.json cargo "${T[@]}" p_sql | tee "$E/p_sql.log"
grep -Fx 'test p_sql ... ok' "$E/p_sql.log"

# Freeze P outputs before any S code sees them.
cd "$Q/p"
find . -type f -print0 | LC_ALL=C sort -z | xargs -0 shasum -a 256 > "$E/p.sha256"
chmod -R a-w "$Q/p"
chmod a-w "$E/p-report.json" "$E/p.sha256"

# S: shipped source reads copies of P outputs.
cd "$W/src-s"
export CARGO_TARGET_DIR=$Q/target-s V042_READ_DIR=$Q/s-read V042_P_REPORT=$E/p-report.json
cargo "${T[@]}" read_outputs | tee "$E/read_outputs-s.log"
grep -Fx 'test read_outputs ... ok' "$E/read_outputs-s.log"
V042_REPORT=$E/s-report.json cargo "${T[@]}" s_sql | tee "$E/s_sql.log"
grep -Fx 'test s_sql ... ok' "$E/s_sql.log"

# Nothing frozen or tracked moved.
cd "$Q/p"
find . -type f -print0 | LC_ALL=C sort -z | xargs -0 shasum -a 256 > "$E/p-after.sha256"
cmp "$E/p.sha256" "$E/p-after.sha256"
(cd "$Q/frozen/corpus" && shasum -a 256 -c "$E/frozen.sha256")
(cd "$Q/frozen" && shasum -a 256 -c "$E/state.sha256")
for side in s p; do
  cd "$W/src-$side"
  git diff --exit-code HEAD --
  shasum -a 256 -c "$E/overlay-$side.txt"
  shasum -a 256 -c "$E/locks-$side.txt"
done

cd "$Q"
# Digests of the reports and logs. No database, backup or archive leaves the runner.
shasum -a 256 evidence/* > SHA256SUMS
shasum -a 256 -c SHA256SUMS
cat SHA256SUMS
