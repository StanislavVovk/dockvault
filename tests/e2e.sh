#!/usr/bin/env bash
set -euo pipefail

BIN=${BIN:-target/debug/dockvault}
P=dv-ci
WORK=$(mktemp -d)
DEST="$WORK/backups"
MINIO_IMAGE=${MINIO_IMAGE:-cgr.dev/chainguard/minio@sha256:fdbc0d5b977a24ad86a8525f49c6bec64fe869742f92b9009957e67f80729ae4}
failures=0

cleanup() {
    docker ps -aq --filter "name=^$P-" | xargs -r docker rm -f -v >/dev/null 2>&1 || true
    docker volume ls -q --filter "name=^$P-" | xargs -r docker volume rm >/dev/null 2>&1 || true
    docker run --rm -v "$WORK:/w" alpine:3 sh -c 'rm -rf /w/*' >/dev/null 2>&1 || true
    rm -rf "$WORK"
}
trap cleanup EXIT

step() { printf '\n== %s\n' "$*"; }
ok() { printf '   ✓ %s\n' "$*"; }
fail() { printf '   ✗ %s\n' "$*"; failures=$((failures + 1)); }
check() {
    local what=$1
    shift
    if "$@" >"$WORK/last.log" 2>&1; then
        ok "$what"
    else
        fail "$what"
        tail -n 15 "$WORK/last.log" | sed 's/^/      /'
    fi
}
check_fails() {
    local what=$1
    shift
    local code=0
    "$@" >"$WORK/last.log" 2>&1 || code=$?
    if [ "$code" -ge 1 ] && [ "$code" -le 125 ]; then
        ok "$what"
    else
        fail "$what (exit code $code)"
        tail -n 15 "$WORK/last.log" | sed 's/^/      /'
    fi
}
no_secret() {
    local what=$1
    shift
    if [ ! -e "${!#}" ]; then
        fail "$what: ${!#} does not exist"
    elif grep -rqaE "$secrets" "$@"; then
        fail "$what"
    else
        ok "$what"
    fi
}
wait_for() {
    local what=$1
    shift
    for _ in $(seq 1 120); do
        if "$@" >/dev/null 2>&1; then return 0; fi
        sleep 1
    done
    fail "$what did not start"
    return 1
}
rclone_m() {
    docker run --rm --network "container:$P-minio" \
        -e RCLONE_CONFIG_M_TYPE=s3 -e RCLONE_CONFIG_M_PROVIDER=Minio \
        -e RCLONE_CONFIG_M_ENDPOINT=http://127.0.0.1:9000 \
        -e RCLONE_CONFIG_M_ACCESS_KEY_ID=ciadmin -e RCLONE_CONFIG_M_SECRET_ACCESS_KEY=ci-secret-1 \
        --entrypoint sh rclone/rclone:1 -c "$1" 2>/dev/null
}

pg_rows() { docker exec "$P-pg" psql -U postgres -d shop -Atc 'SELECT count(*) FROM orders'; }
mongo_docs() {
    docker exec "$P-mongo" mongosh --quiet -u admin -p mongo-secret-1 --authenticationDatabase admin \
        --eval 'db.getSiblingDB("app").items.countDocuments()'
}
secrets='pg-secret-1|maria-secret-1|mongo-secret-1|redis-secret-1|ci-secret-1|bind-secret-1'
maria() { docker exec -e MYSQL_PWD=maria-secret-1 "$P-maria" mariadb -uroot -N -B "$@"; }

step "start services"
docker run -d --name "$P-pg" -e POSTGRES_PASSWORD=pg-secret-1 -e POSTGRES_DB=shop postgres:16 >/dev/null
docker run -d --name "$P-maria" -e MARIADB_ROOT_PASSWORD=maria-secret-1 -e MARIADB_DATABASE=kiwi mariadb:11 >/dev/null
docker run -d --name "$P-mongo" -e MONGO_INITDB_ROOT_USERNAME=admin -e MONGO_INITDB_ROOT_PASSWORD=mongo-secret-1 mongo:7 >/dev/null
docker run -d --name "$P-redis" -e REDIS_PASSWORD=redis-secret-1 redis:7 redis-server --requirepass redis-secret-1 >/dev/null
docker volume create "$P-files-data" >/dev/null
docker run -d --name "$P-files" -v "$P-files-data:/srv" alpine:3 \
    sh -c 'seq 1 50000 > /srv/n.txt; echo hello > /srv/a.txt; sleep 3600' >/dev/null
mkdir -p "$WORK/bind/sub"
echo photo >"$WORK/bind/data.txt"
echo "TOKEN=bind-secret-1" >"$WORK/bind/.env"
echo "bind-secret-1" >"$WORK/bind/sub/server.pem"
docker run -d --name "$P-bind" -v "$WORK/bind:/app/data" alpine:3 sleep 3600 >/dev/null
docker run -d --name "$P-minio" -e MINIO_ROOT_USER=ciadmin -e MINIO_ROOT_PASSWORD=ci-secret-1 \
    "$MINIO_IMAGE" server /data >/dev/null

wait_for postgres sh -c "docker logs $P-pg 2>&1 | grep -q 'init process complete' && docker exec $P-pg pg_isready -U postgres"
wait_for mariadb docker exec -e MYSQL_PWD=maria-secret-1 "$P-maria" mariadb -uroot -e 'select 1'
wait_for mongo sh -c "docker exec $P-mongo sh -c '[ \"\$(cat /proc/1/comm)\" = mongod ]' && docker exec $P-mongo mongosh --quiet --eval 1"
wait_for minio rclone_m 'rclone lsd m:'
sleep 2

step "seed data"
docker exec "$P-pg" psql -U postgres -d shop -qc \
    "CREATE TABLE orders AS SELECT g AS id, g * 10 AS total FROM generate_series(1, 1000) g"
docker exec -e MYSQL_PWD=maria-secret-1 "$P-maria" mariadb -uroot kiwi \
    -e "CREATE TABLE t(id INT PRIMARY KEY); INSERT INTO t VALUES (1),(2),(3); CREATE USER 'ciuser'@'%' IDENTIFIED BY 'x'"
docker exec "$P-mongo" mongosh --quiet -u admin -p mongo-secret-1 --authenticationDatabase admin \
    --eval 'db.getSiblingDB("app").items.insertMany([...Array(100).keys()].map(i => ({i})))' >/dev/null
docker exec -e REDISCLI_AUTH=redis-secret-1 "$P-redis" \
    sh -c 'for i in $(seq 1 100); do echo "SET k$i v$i"; done | redis-cli --no-auth-warning >/dev/null'
rclone_m 'mkdir -p /s && echo doc > /s/a.txt && echo img > /s/b.png && rclone copy /s m:uploads'

step "backup"
LOGDIR="$WORK/state"
if XDG_STATE_HOME="$LOGDIR" DOCKVAULT_LOG_FORMAT=json "$BIN" backup --jobs 3 --with-binds --dest "$DEST" \
    "$P-pg" "$P-maria" "$P-mongo" "$P-redis" "$P-files" "$P-minio" "$P-bind"; then
    ok "all seven services backed up"
else
    fail "backup exit code"
fi
check "seven backup folders" test "$(find "$DEST" -maxdepth 2 -name manifest.json | wc -l)" -eq 7
check "manifests are private (600)" test -z "$(find "$DEST" -name manifest.json ! -perm 600)"
no_secret "no secret in manifests or service.json" --include=*.json "$DEST"
no_secret "no secret in the log" "$LOGDIR/dockvault/dockvault.log"
check "json log has seven results" test "$(grep -c '"event":"backup_done"' "$LOGDIR/dockvault/dockvault.log")" -eq 7
bindtar=$(ls "$DEST"/"$P"-bind_backup_*/volumes/*.tar.gz)
check "bind archive has the data" sh -c "tar -tzf '$bindtar' | grep -q '^./data.txt$'"
check "bind archive has no .env or keys" sh -c "! tar -tzf '$bindtar' | grep -qE '\.env|\.pem'"

step "verify"
check "verify passes" "$BIN" verify "$DEST"
pgdump=$(ls "$DEST"/"$P"-pg_backup_*/shop.dump)
cp "$pgdump" "$WORK/good.dump"
printf 'X' | dd of="$pgdump" bs=1 seek=100 conv=notrunc 2>/dev/null
check_fails "verify finds a damaged file" "$BIN" verify "$DEST"
cp "$WORK/good.dump" "$pgdump"

step "test-restore"
check "test-restore of every backup" "$BIN" test-restore "$DEST"
cp "$WORK/last.log" "$WORK/test-restore.log"
check "volumes are reported as verified only" grep -q "verified only" "$WORK/test-restore.log"

step "restore"
docker exec "$P-pg" psql -U postgres -d shop -qc "DROP TABLE orders"
check "postgres restore" "$BIN" restore --yes "$DEST"/"$P"-pg_backup_*
check "postgres rows are back" test "$(pg_rows)" = 1000

docker exec "$P-files" sh -c 'echo BROKEN > /srv/a.txt; rm /srv/n.txt; echo x > /srv/extra.txt'
check "volume restore" "$BIN" restore --yes "$DEST"/"$P"-files_backup_*
check "volume files are back" test "$(docker exec "$P-files" cat /srv/a.txt)" = hello
check "deleted volume file is back" docker exec "$P-files" test -f /srv/n.txt
check "volume is emptied before refilling" sh -c "! docker exec $P-files test -e /srv/extra.txt"

echo CHANGED >"$WORK/bind/data.txt"
echo keep >"$WORK/bind/extra.txt"
check "bind folder restore" "$BIN" restore --yes "$DEST"/"$P"-bind_backup_*
check "bind data is back" test "$(cat "$WORK/bind/data.txt")" = photo
check "bind restore keeps .env and other files" test -f "$WORK/bind/.env" -a -f "$WORK/bind/extra.txt"

maria kiwi -e "DROP TABLE t; DROP USER 'ciuser'@'%'"
check "mysql restore without users" "$BIN" restore --yes "$DEST"/"$P"-maria_backup_*
check "mysql rows are back" test "$(maria kiwi -e 'SELECT COUNT(*) FROM t')" = 3
check "mysql users are untouched without --with-users" test "$(maria -e "SELECT COUNT(*) FROM mysql.user WHERE user='ciuser'")" = 0
check "mysql restore with users" "$BIN" restore --yes --with-users "$DEST"/"$P"-maria_backup_*
check "mysql user is back with --with-users" test "$(maria -e "SELECT COUNT(*) FROM mysql.user WHERE user='ciuser'")" = 1

check_fails "redis restore explains the manual steps" "$BIN" restore --yes "$DEST"/"$P"-redis_backup_*
cp "$WORK/last.log" "$WORK/redis-restore.log"
check "redis message mentions the steps" grep -q "stop the container" "$WORK/redis-restore.log"

docker exec "$P-mongo" mongosh --quiet -u admin -p mongo-secret-1 --authenticationDatabase admin \
    --eval 'db.getSiblingDB("app").items.drop()' >/dev/null
check "mongo restore" "$BIN" restore --yes "$DEST"/"$P"-mongo_backup_*
check "mongo documents are back" test "$(mongo_docs)" = 100

rclone_m 'rclone purge m:uploads'
check "minio restore" "$BIN" restore --yes "$DEST"/"$P"-minio_backup_*
check "minio objects are back" test "$(rclone_m 'rclone lsf m:uploads' | wc -l)" -eq 2

step "off-site copy and download"
rclone_m 'rclone mkdir m:offsite'
minio_ip=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$P-minio")
printf 'ci-secret-1\n' >"$WORK/s3.secret"
printf 'crypt-secret-1\n' >"$WORK/crypt.pass"
cat >"$WORK/offsite.toml" <<EOF
[[offsite]]
name = "s3"
type = "s3"
provider = "Minio"
endpoint = "http://$minio_ip:9000"
access_key_id = "ciadmin"
secret_access_key_file = "$WORK/s3.secret"
encrypt_password_file = "$WORK/crypt.pass"
bucket = "offsite"
path = "ci"
EOF
chmod 600 "$WORK"/offsite.toml "$WORK"/s3.secret "$WORK"/crypt.pass
check "backup is copied off-site" env DOCKVAULT_CONFIG="$WORK/offsite.toml" "$BIN" backup --dest "$WORK/offsite" "$P-pg"
name=$(basename "$WORK/offsite/$P"-pg_backup_*)
check "download --list shows it" sh -c "DOCKVAULT_CONFIG='$WORK/offsite.toml' '$BIN' download --list | grep -qx '$name'"
check "download decrypts and verifies" env DOCKVAULT_CONFIG="$WORK/offsite.toml" "$BIN" download --dest "$WORK/back" "$name"
check "downloaded files are identical" diff -r "$WORK/offsite/$name" "$WORK/back/$name"
check "downloaded backup restores" "$BIN" test-restore "$WORK/back"
check "download is private" test -z "$(find "$WORK/back" -perm /077)"
check_fails "download does not overwrite" env DOCKVAULT_CONFIG="$WORK/offsite.toml" "$BIN" download --dest "$WORK/back" "$name"
cp "$WORK/last.log" "$WORK/overwrite.log"
check "overwrite is refused for the right reason" grep -q "already exists" "$WORK/overwrite.log"
remote_files=$(rclone_m 'rclone lsf -R --files-only m:offsite/ci')
check "remote copy exists" test -n "$remote_files"
check "remote names are encrypted" test -z "$(printf '%s' "$remote_files" | grep -E '_backup_|manifest' || true)"

step "off-site retention, damage and interruption"
plain="$WORK/plain.toml"
grep -v encrypt_password_file "$WORK/offsite.toml" | sed 's/path = "ci"/path = "plain"/' >"$plain"
echo 'keep_days = 1' >>"$plain"
chmod 600 "$plain"
old="$P-pg_backup_2000-01-01_000000"
other="$P-other_backup_2000-01-01_000000"
rclone_m "echo x | rclone rcat m:offsite/plain/$old/x.dump; echo x | rclone rcat m:offsite/plain/$other/x.dump"
check "backup to a target with keep_days" env DOCKVAULT_CONFIG="$plain" "$BIN" backup --dest "$WORK/plain" "$P-pg"
name=$(basename "$WORK/plain/$P"-pg_backup_*)
folders=$(rclone_m 'rclone lsf --dirs-only m:offsite/plain' | sort | tr -d '\n')
check "only the old backup of this service is removed" test "$folders" = "$(printf '%s/\n%s/\n' "$other" "$name" | sort | tr -d '\n')"
DOCKVAULT_CONFIG="$plain" "$BIN" download --list >"$WORK/list.log" 2>/dev/null || true
check "unfinished uploads are not listed" test "$(cat "$WORK/list.log")" = "$name"
rclone_m "rclone copyto m:offsite/plain/$name/shop.dump m:offsite/good.dump && echo broken | rclone rcat m:offsite/plain/$name/shop.dump"
check_fails "damaged download fails" env DOCKVAULT_CONFIG="$plain" "$BIN" download --dest "$WORK/back2" "$name"
check "damaged download does not look like a backup" test ! -e "$WORK/back2/$name"
rclone_m "rclone copyto m:offsite/good.dump m:offsite/plain/$name/shop.dump"
check "download can be repeated after the repair" env DOCKVAULT_CONFIG="$plain" "$BIN" download --dest "$WORK/back2" "$name"
check "repaired download is identical" diff -r "$WORK/plain/$name" "$WORK/back2/$name"

sed 's#^endpoint = .*#endpoint = "http://10.255.255.1:9000"#' "$plain" >"$WORK/dead.toml"
chmod 600 "$WORK/dead.toml"
DOCKVAULT_CONFIG="$WORK/dead.toml" "$BIN" backup --dest "$WORK/dead" "$P-pg" >"$WORK/dead.log" 2>&1 &
pid=$!
for _ in $(seq 300); do grep -q 's3: copying' "$WORK/dead.log" && break; sleep 0.1; done
sleep 1
kill -INT "$pid"
code=0
wait "$pid" || code=$?
check "ctrl+c during the upload ends with an error" test "$code" -ne 0
check "ctrl+c during the upload is reported" grep -q 'interrupted, the copy there is incomplete' "$WORK/dead.log"
check "local backup survives an interrupted upload" "$BIN" verify "$WORK/dead"
check "interrupted upload leaves no helper" test -z "$(docker ps -aq --filter "label=dockvault.pid=$pid")"

step "cancel"
docker volume create "$P-big-data" >/dev/null
docker run --rm -v "$P-big-data:/d" alpine:3 sh -c 'head -c 400000000 /dev/urandom > /d/big.bin'
docker run -d --name "$P-big" -v "$P-big-data:/d" alpine:3 sleep 3600 >/dev/null
"$BIN" backup --dest "$WORK/cancel" "$P-big" >"$WORK/cancel.log" 2>&1 &
pid=$!
sleep 3
kill -INT "$pid"
code=0
wait "$pid" || code=$?
check "ctrl+c ends the run with an error" test "$code" -ne 0
check "cancelled run is marked cancelled" grep -rq '"status": "cancelled"' "$WORK/cancel"
check "no unfinished files are left" test -z "$(find "$WORK/cancel" -name '*.partial')"

check "no helper containers left" test "$(docker ps -aq --filter label=dockvault.helper=true | wc -l)" -eq 0

printf '\n'
if [ "$failures" -gt 0 ]; then
    echo "$failures check(s) failed"
    exit 1
fi
echo "all checks passed"
