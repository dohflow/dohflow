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

# Synthetic baseline, generated on S by the reviewed capture test (its capture.md commands).
cd "$W/src-capture"
export CARGO_TARGET_DIR=$Q/target-capture
export V042_CORPUS_DIR=$G/corpus V042_STATE=$G/state.json V042_BINDING=$G/binding.json
overlay=$(shasum -a 256 < "$G/overlay.txt" | cut -d' ' -f1)
amalgamation=$(cut -d' ' -f1 "$E/engine-capture.txt")
grep -F "$amalgamation" docs/architecture/stack.md
jq -n --arg source "$S" --arg overlay "$overlay" --arg amalgamation "$amalgamation" --rawfile locks "$G/locks.txt" --rawfile features "$G/features.txt" --rawfile toolchain "$G/toolchain.txt" '$ARGS.named' > "$V042_BINDING"
C=(test --locked --offline -p finance-kernel -p db-worker --test v042_baseline_capture --test v042_baseline_sql -- --ignored --exact)
cargo "${C[@]}" capture_corpus | tee "$G/capture.log"
grep -Fx 'test capture_corpus ... ok' "$G/capture.log"
V042_CORPUS_SHA256=$(shasum -a 256 < "$V042_CORPUS_DIR/corpus.json" | cut -d' ' -f1)
export V042_CORPUS_SHA256
cargo "${C[@]}" capture_state | tee "$G/sql.log"
grep -Fx 'test capture_state ... ok' "$G/sql.log"
git diff --exit-code "$S" --
shasum -a 256 -c "$G/overlay.txt"
cd "$G"
shasum -a 256 corpus/corpus.json corpus/vault.db corpus/vault.db.envelope corpus/vault.db-wal corpus/backup-v2.pcfobk corpus/blobs/* *.txt *.json *.log > SHA256SUMS
shasum -a 256 -c SHA256SUMS
chmod -R a-w "$G"
shasum -a 256 < SHA256SUMS | cut -d' ' -f1 > "$E/generated-sums.txt"

# S replays what it just generated, before P sees it.
cd "$W/src-capture"
V042_STATE_SHA256=$(shasum -a 256 < "$V042_STATE" | cut -d' ' -f1)
export V042_STATE_SHA256
for name in replay_production_paths replay_state replay_refusals; do
  cargo "${C[@]}" "$name" | tee "$E/$name.log"
  grep -Fx "test $name ... ok" "$E/$name.log"
done
(cd "$G" && shasum -a 256 -c SHA256SUMS)

# Generated S inputs: verify, copy, verify the copy.
F=$G
(cd "$F" && shasum -a 256 -c SHA256SUMS)
cp -R "$F" "$Q/frozen"
(
  cd "$Q/frozen"
  sums=$(shasum -a 256 < SHA256SUMS | cut -d' ' -f1)
  recorded=$(cat "$E/generated-sums.txt")
  test "$sums" = "$recorded"
  shasum -a 256 -c SHA256SUMS
)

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

# S: format reference from the generated S bytes.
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
(cd "$F" && shasum -a 256 -c SHA256SUMS)
(cd "$Q/frozen" && shasum -a 256 -c SHA256SUMS)
for side in s p; do
  cd "$W/src-$side"
  git diff --exit-code HEAD --
  shasum -a 256 -c "$E/overlay-$side.txt"
  shasum -a 256 -c "$E/locks-$side.txt"
done

cd "$Q"
shasum -a 256 evidence/* > SHA256SUMS
shasum -a 256 -c SHA256SUMS
test ! -e qualification.tar
COPYFILE_DISABLE=1 tar -cf qualification.tar SHA256SUMS evidence p generated
chmod a-w qualification.tar
shasum -a 256 qualification.tar SHA256SUMS
