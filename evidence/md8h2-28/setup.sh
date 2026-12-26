# EVIDENCE ONLY, never merged (personal-cfo-md8h2.28). No Cargo here.
# Verify the three checkouts, copy the reviewed test-only files into them, and decode the frozen
# capture from P's public fixtures. Nothing is captured or regenerated here.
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
mkdir "$Q"
mkdir "$Q/tmp" "$E" "$Q/p" "$Q/p-read" "$Q/s-read" "$G" "$Q/frozen" "$Q/frozen/corpus" "$Q/frozen/corpus/blobs"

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
    cp "$G/overlay.txt" "$E/overlay-capture.txt"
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

# The frozen S capture (schema68.tar, captured and independently replayed on S) as checked in at P:
# base64 members plus state. Member and manifest digests below are the frozen capture's own.
FIXTURE=$W/src-p/crates/finance-kernel/tests/fixtures/sqlcipher-4.14.0.json
STATE_FIXTURE=$W/src-p/crates/db-worker/tests/fixtures/sqlcipher-4.14.0-state.json
printf '%s  %s\n' \
  1c47a153da612ede47e7d0d961200ee44602e27f3147b4028fe43cbd451b7b31 "$FIXTURE" \
  12d3b9cbbd0fadf4241a6fa81dd034e5505f6889b583ebab163570b509e30bfe "$STATE_FIXTURE" | shasum -a 256 -c -
cat > "$E/frozen.sha256" <<'SUMS'
37fcf9a9f98d7b0ac0b4bd81649b08c3db1b89cbefcdf1629ed86ae64d1b0703  corpus.json
0a2fe85d261ba8ae7a62bfbf23489a46c5f02b8c3afae7a187ed5bcb2b28f863  vault.db
1dd7940619dfb27fa82450c50160bb95aef0f21d2e8f3eb2dbda68d1b1f528a3  vault.db.envelope
e65a8b1aac88a2bbee19660d1c1fb9374de88a59da918b8e5600bbdb73fbf3a9  vault.db-wal
d5fb9807ffc0f020fa6ea8568b3992eab298da7c395cc69d6c51bf27125685de  backup-v2.pcfobk
5cd4bb25d1eabbbdf2e990a0b4feaa217df014ade227fc38359013f9d5e494bc  blobs/d6f7b9c795c02ea835a2b1995875ab4a46bdc1251eb47a45e9e259c2240bbd64
SUMS
cd "$Q/frozen/corpus"
members='{}'
while read -r _ name; do
  test "$name" != corpus.json || continue
  jq -er --arg name "$name" '.files[$name].base64' "$FIXTURE" | base64 --decode > "$name"
  bytes=$(wc -c < "$name")
  members=$(jq --arg name "$name" --argjson bytes "$bytes" --slurpfile f "$FIXTURE" '.[$name]={bytes:$bytes,sha256:$f[0].files[$name].sha256}' <<< "$members")
done < "$E/frozen.sha256"
# The capture's manifest, rebuilt byte for byte; the last value is the digest of its attachment text.
jq -S -j -n --slurpfile f "$FIXTURE" --argjson members "$members" '$f[0] as $f | {source: $f.provenance.capture_base_commit, schema_version: $f.provenance.schema_version, cipher_version: $f.provenance.sqlcipher, sqlite_version: $f.provenance.sqlite, members: $members, attachment_id: $f.attachment_id, attachment_plaintext_sha256: "c4089106c1504c35adf69311e08431f51bf45883d783756f9c301f7e9f13ef35", settled: $f.settled, committed_wal: $f.committed_wal}' > corpus.json
shasum -a 256 -c "$E/frozen.sha256"
echo "setup ok"
