# EVIDENCE ONLY, never merged (personal-cfo-md8h2.28). No Cargo here.
# Verify the three checkouts and copy the reviewed test-only files into them.
# QUAL_ROOT holds overlay/, src-capture/, src-s/, src-p/. QUAL_OUT must not exist.
set -euo pipefail
set -C
umask 077
cd -P "$QUAL_ROOT"
W=$PWD
Q=$QUAL_OUT
V=$W/overlay/evidence/md8h2-28
E=$Q/evidence
G=$Q/generated
S=3d4632191590b8c6f55520f56b815df23550053c
P=07fc16daa456ddd02e4b2c6f71bb6b8f61f10e64
STREE=f0b3892d6706d921df66602c9505e084276b5599
PTREE=e7cc1224ec9286c713140ac7c172266118cf0ad5
MIGRATIONS=8a79bea780e5810359ea3b82932e42fdb04f34753bc5f019d9bf743cf9125f3d
CAPTURE_OVERLAY=ad8d2124dc12e6056fa91c2e0d74335e9c7b5bd868687d165061cf5a3691c18f
OVERLAY=b670561d6173ecef589c3811763afb1e061439b2103e2ae7fab002bb8ff6b2ba
mkdir "$Q" "$Q/tmp" "$E" "$Q/p" "$Q/p-read" "$Q/s-read" "$G"

for side in capture s p; do
  cd "$W/src-$side"
  if test "$side" = p; then commit=$P tree=$PTREE; else commit=$S tree=$STREE; fi
  head=$(git rev-parse HEAD)
  test "$head" = "$commit"
  seen=$(git rev-parse 'HEAD^{tree}')
  test "$seen" = "$tree"
  clean=$(git status --porcelain --ignored -uall)
  test -z "$clean"
  migrations=$(shasum -a 256 < crates/db-worker/src/migrations.rs | cut -d' ' -f1)
  test "$migrations" = "$MIGRATIONS"
  if test "$side" = capture; then
    A=crates/finance-kernel/tests/v042_baseline_capture.rs
    D=crates/db-worker/tests/v042_baseline_sql.rs
    cp "$V/v042_baseline_capture.rs" "$A"
    cp "$V/v042_baseline_sql.rs" "$D"
    shasum -a 256 "$A" "$D" > "$G/overlay.txt"
    overlay=$(shasum -a 256 < "$G/overlay.txt" | cut -d' ' -f1)
    test "$overlay" = "$CAPTURE_OVERLAY"
    echo "$commit" > "$G/source.txt"
    shasum -a 256 Cargo.lock apps/desktop/src-tauri/Cargo.lock pnpm-lock.yaml > "$G/locks.txt"
  else
    A=crates/finance-kernel/tests/v042_qual.rs
    D=crates/db-worker/tests/v042_qual_sql.rs
    cp "$V/v042_qual_r2.rs" "$A"
    cp "$V/v042_qual_sql_r2.rs" "$D"
    shasum -a 256 "$A" "$D" > "$E/overlay-$side.txt"
    overlay=$(shasum -a 256 < "$E/overlay-$side.txt" | cut -d' ' -f1)
    test "$overlay" = "$OVERLAY"
    shasum -a 256 Cargo.lock apps/desktop/src-tauri/Cargo.lock pnpm-lock.yaml > "$E/locks-$side.txt"
  fi
done
echo "setup ok"
