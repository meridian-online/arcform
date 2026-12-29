#!/bin/sh
# Start or stop the services tests/live_services.rs talks to, in Docker: PostgreSQL, MySQL,
# SQL Server, MongoDB, an S3-compatible store, an Azure Blob emulator, HDFS, FTP and SFTP
# servers, and an HTTP server that echoes each request. Their addresses, passwords and
# pinned images are in tests/services/services.env.
#
#   scripts/test-services.sh up      start those not already running, and wait for each
#   scripts/test-services.sh down    remove them and everything they hold
#
# `up` leaves a running container alone unless what it was started from has changed, so
# several checkouts can share one set.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
services="$root/tests/services"
# shellcheck source=tests/services/services.env
. "$services/services.env"

names="postgres mysql mssql mongodb mongodb-rs s3 azure hdfs ftp sftp http"
files_image=arc-test-files
# How long a service has to answer, counted from when its container starts. HDFS is the
# slowest: a Mac runs its image emulated.
wait_seconds=240
# What a container was started from; one carrying another value is replaced.
config=$(cat "$0" "$services/services.env" "$services/files/"* "$services/hdfs/"* | cksum | tr ' ' '-')

# run <name> <host port>:<container port> <docker run arguments...>
run() {
  name=$1 ports=$2
  shift 2
  docker rm --force --volumes "arc-test-$name" >/dev/null 2>&1 || true
  docker run --detach --name "arc-test-$name" --label "arc-test-config=$config" \
    --publish "$ARC_TEST_HOST:$ports" "$@" >/dev/null
}

current() {
  state=$(docker inspect --format \
    '{{.State.Running}} {{index .Config.Labels "arc-test-config"}}' "arc-test-$1" 2>/dev/null) || return 1
  [ "$state" = "true $config" ]
}

start() {
  case "$1" in
    postgres)
      run postgres "$ARC_TEST_POSTGRES_PORT:5432" \
        --env POSTGRES_USER="$ARC_TEST_USER" --env POSTGRES_PASSWORD="$ARC_TEST_PASSWORD" \
        --env POSTGRES_DB="$ARC_TEST_DATABASE" "$ARC_TEST_POSTGRES_IMAGE" ;;
    mysql)
      run mysql "$ARC_TEST_MYSQL_PORT:3306" \
        --env MYSQL_USER="$ARC_TEST_USER" --env MYSQL_PASSWORD="$ARC_TEST_PASSWORD" \
        --env MYSQL_DATABASE="$ARC_TEST_DATABASE" --env MYSQL_RANDOM_ROOT_PASSWORD=yes \
        "$ARC_TEST_MYSQL_IMAGE" ;;
    mssql)
      case "$(docker info --format '{{.Architecture}}' 2>/dev/null || true)" in
        aarch64|arm64)
          run mssql "$ARC_TEST_MSSQL_PORT:1433" \
            --env ACCEPT_EULA=Y --env MSSQL_PID=Developer \
            --env MSSQL_SA_PASSWORD="$ARC_TEST_MSSQL_SA_PASSWORD" \
            "$ARC_TEST_MSSQL_ARM64_IMAGE" ;;
        *)
          run mssql "$ARC_TEST_MSSQL_PORT:1433" --platform linux/amd64 \
            --env ACCEPT_EULA=Y --env MSSQL_PID=Developer \
            --env MSSQL_SA_PASSWORD="$ARC_TEST_MSSQL_SA_PASSWORD" \
            "$ARC_TEST_MSSQL_IMAGE" ;;
      esac ;;
    mongodb)
      run mongodb "$ARC_TEST_MONGODB_PORT:27017" \
        --env MONGO_INITDB_ROOT_USERNAME="$ARC_TEST_USER" \
        --env MONGO_INITDB_ROOT_PASSWORD="$ARC_TEST_PASSWORD" "$ARC_TEST_MONGODB_IMAGE" ;;
    mongodb-rs)
      # shellcheck disable=SC2016
      run mongodb-rs "$ARC_TEST_MONGODB_RS_PORT:$ARC_TEST_MONGODB_RS_PORT" \
        --env MONGO_INITDB_ROOT_USERNAME="$ARC_TEST_USER" \
        --env MONGO_INITDB_ROOT_PASSWORD="$ARC_TEST_PASSWORD" \
        --env ARC_TEST_MONGODB_RS_NAME="$ARC_TEST_MONGODB_RS_NAME" \
        --env ARC_TEST_MONGODB_RS_PORT="$ARC_TEST_MONGODB_RS_PORT" \
        --entrypoint /bin/sh "$ARC_TEST_MONGODB_IMAGE" -c '
          printf "%s\n" "YXJjLXRlc3QtbW9uZ29kYi1yZXBsaWNhLXNldC1rZXlmaWxlLXNlY3JldA==" > /tmp/mongo-keyfile
          chmod 400 /tmp/mongo-keyfile
          chown mongodb:mongodb /tmp/mongo-keyfile 2>/dev/null || true
          exec docker-entrypoint.sh mongod \
            --replSet "$ARC_TEST_MONGODB_RS_NAME" \
            --keyFile /tmp/mongo-keyfile \
            --port "$ARC_TEST_MONGODB_RS_PORT" \
            --bind_ip_all
        ' ;;
    s3)
      run s3 "$ARC_TEST_S3_PORT:7070" \
        --env ROOT_ACCESS_KEY="$ARC_TEST_USER" --env ROOT_SECRET_KEY="$ARC_TEST_PASSWORD" \
        --volume /data "$ARC_TEST_S3_IMAGE" posix /data ;;
    azure)
      run azure "$ARC_TEST_AZURE_PORT:10000" \
        --env AZURITE_ACCOUNTS="$ARC_TEST_USER:$ARC_TEST_AZURE_KEY" "$ARC_TEST_AZURE_IMAGE" \
        azurite-blob --blobHost 0.0.0.0 --inMemoryPersistence --skipApiVersionCheck ;;
    hdfs)
      run hdfs "$ARC_TEST_HDFS_PORT:9870" --platform linux/amd64 \
        --publish "$ARC_TEST_HOST:$ARC_TEST_HDFS_DATA_PORT:$ARC_TEST_HDFS_DATA_PORT" \
        --env HADOOP_USER_NAME="$ARC_TEST_USER" --env HDFS_ADDRESS="$ARC_TEST_HOST" \
        --env HDFS_DATA_PORT="$ARC_TEST_HDFS_DATA_PORT" \
        --entrypoint /bin/bash "$ARC_TEST_HDFS_IMAGE" -c "$(cat "$services/hdfs/start.sh")" ;;
    ftp)
      run ftp "$ARC_TEST_FTP_PORT:21" \
        --publish "$ARC_TEST_HOST:$ARC_TEST_FTP_PASSIVE_FIRST-$ARC_TEST_FTP_PASSIVE_LAST:$ARC_TEST_FTP_PASSIVE_FIRST-$ARC_TEST_FTP_PASSIVE_LAST" \
        --env FILES_USER="$ARC_TEST_USER" --env FILES_PASSWORD="$ARC_TEST_PASSWORD" \
        --env FTP_ADDRESS="$ARC_TEST_HOST" --env FTP_PASSIVE_FIRST="$ARC_TEST_FTP_PASSIVE_FIRST" \
        --env FTP_PASSIVE_LAST="$ARC_TEST_FTP_PASSIVE_LAST" "$files_image" ftp ;;
    sftp)
      run sftp "$ARC_TEST_SFTP_PORT:22" \
        --env FILES_USER="$ARC_TEST_USER" --env FILES_PASSWORD="$ARC_TEST_PASSWORD" \
        "$files_image" sftp ;;
    http)
      run http "$ARC_TEST_HTTP_PORT:8080" "$ARC_TEST_HTTP_IMAGE" ;;
  esac
}

# Whether the service answers. The databases are asked over their network address, since
# each image first runs a private server to set itself up, which answers locally.
ready() {
  case "$1" in
    postgres)
      docker exec arc-test-postgres pg_isready --quiet --host 127.0.0.1 --username "$ARC_TEST_USER" &&
        nc -z "$ARC_TEST_HOST" "$ARC_TEST_POSTGRES_PORT" ;;
    mysql)
      docker exec --env MYSQL_PWD="$ARC_TEST_PASSWORD" arc-test-mysql mysql --protocol=tcp \
        --host 127.0.0.1 --user "$ARC_TEST_USER" --execute 'SELECT 1' "$ARC_TEST_DATABASE" &&
        nc -z "$ARC_TEST_HOST" "$ARC_TEST_MYSQL_PORT" ;;
    mssql)
      if docker exec arc-test-mssql test -x /opt/mssql-tools18/bin/sqlcmd; then
        docker exec arc-test-mssql /opt/mssql-tools18/bin/sqlcmd -S 127.0.0.1 -U sa \
          -P "$ARC_TEST_MSSQL_SA_PASSWORD" -C -b -Q \
          "IF DB_ID(N'$ARC_TEST_DATABASE') IS NULL CREATE DATABASE [$ARC_TEST_DATABASE];
           IF SUSER_ID(N'$ARC_TEST_USER') IS NULL
             CREATE LOGIN [$ARC_TEST_USER] WITH PASSWORD = N'$ARC_TEST_PASSWORD', CHECK_POLICY = OFF, DEFAULT_DATABASE = [$ARC_TEST_DATABASE];
           ALTER SERVER ROLE sysadmin ADD MEMBER [$ARC_TEST_USER];
           SELECT 1;"
      else
        duckdb -no-init -c "
          INSTALL mssql FROM community;
          LOAD mssql;
          CREATE TEMP SECRET s (TYPE mssql, HOST '$ARC_TEST_HOST', PORT $ARC_TEST_MSSQL_PORT, DATABASE 'master', USER 'sa', PASSWORD '$ARC_TEST_MSSQL_SA_PASSWORD', TRUST_SERVER_CERTIFICATE true);
          ATTACH '' AS ms (TYPE mssql, SECRET s);
          SELECT mssql_exec('ms', 'IF DB_ID(N''$ARC_TEST_DATABASE'') IS NULL CREATE DATABASE [$ARC_TEST_DATABASE];');
          SELECT mssql_exec('ms', 'IF SUSER_ID(N''$ARC_TEST_USER'') IS NULL CREATE LOGIN [$ARC_TEST_USER] WITH PASSWORD = N''$ARC_TEST_PASSWORD'', CHECK_POLICY = OFF, DEFAULT_DATABASE = [$ARC_TEST_DATABASE]; ALTER SERVER ROLE sysadmin ADD MEMBER [$ARC_TEST_USER];');"
      fi &&
        nc -z "$ARC_TEST_HOST" "$ARC_TEST_MSSQL_PORT" ;;
    mongodb)
      docker exec arc-test-mongodb sh -c 'mongosh --quiet --host "$(hostname)" \
        --username "$MONGO_INITDB_ROOT_USERNAME" --password "$MONGO_INITDB_ROOT_PASSWORD" \
        --eval "db.adminCommand({ping: 1})"' && nc -z "$ARC_TEST_HOST" "$ARC_TEST_MONGODB_PORT" ;;
    mongodb-rs)
      docker exec --env ARC_TEST_HOST="$ARC_TEST_HOST" arc-test-mongodb-rs sh -c '
        mongosh --quiet --host 127.0.0.1 --port "$ARC_TEST_MONGODB_RS_PORT" \
          --username "$MONGO_INITDB_ROOT_USERNAME" --password "$MONGO_INITDB_ROOT_PASSWORD" \
          --authenticationDatabase admin --eval "
            const h = db.hello();
            if (h.isWritablePrimary && h.setName === process.env.ARC_TEST_MONGODB_RS_NAME) {
              quit(0);
            }
            try {
              const st = rs.status();
              if (st.ok === 1) { quit(1); }
            } catch (e) {
              if (e.code === 94) {
                rs.initiate({
                  _id: process.env.ARC_TEST_MONGODB_RS_NAME,
                  members: [{ _id: 0, host: process.env.ARC_TEST_HOST + \":\" + process.env.ARC_TEST_MONGODB_RS_PORT }]
                });
              }
            }
            quit(1);
          "' && nc -z "$ARC_TEST_HOST" "$ARC_TEST_MONGODB_RS_PORT" ;;
    s3)
      # A folder under the store's root is a bucket.
      docker exec arc-test-s3 mkdir -p "/data/$ARC_TEST_S3_BUCKET" &&
        curl --silent --max-time 5 --output /dev/null "http://$ARC_TEST_HOST:$ARC_TEST_S3_PORT/" ;;
    azure)
      # The container the tests write in: made (201), or there already (409).
      docker exec --env ACCOUNT="$ARC_TEST_USER" --env KEY="$ARC_TEST_AZURE_KEY" \
        --env CONTAINER="$ARC_TEST_AZURE_CONTAINER" arc-test-azure node -e '
          const { ACCOUNT, KEY, CONTAINER } = process.env;
          const headers = { "x-ms-date": new Date().toUTCString(), "x-ms-version": "2021-12-02" };
          const signed = "PUT" + "\n".repeat(12) +
            Object.keys(headers).sort().map((h) => `${h}:${headers[h]}\n`).join("") +
            `/${ACCOUNT}/${ACCOUNT}/${CONTAINER}\nrestype:container`;
          const mac = require("crypto").createHmac("sha256", Buffer.from(KEY, "base64"));
          headers.Authorization = `SharedKey ${ACCOUNT}:${mac.update(signed).digest("base64")}`;
          const path = `/${ACCOUNT}/${CONTAINER}?restype=container`;
          require("http").request({ port: 10000, method: "PUT", path, headers }, (reply) =>
            process.exit([201, 409].includes(reply.statusCode) ? 0 : 1)).end();' &&
        nc -z "$ARC_TEST_HOST" "$ARC_TEST_AZURE_PORT" ;;
    hdfs)
      # A write, not a listing: the name node answers before a data node has joined it.
      curl --silent --fail --location --max-time 10 --request PUT --data-binary ready \
        "http://$ARC_TEST_HOST:$ARC_TEST_HDFS_PORT/webhdfs/v1/ready?op=CREATE&overwrite=true&user.name=$ARC_TEST_USER" ;;
    ftp)
      curl --silent --fail --max-time 5 --user "$ARC_TEST_USER:$ARC_TEST_PASSWORD" \
        "ftp://$ARC_TEST_HOST:$ARC_TEST_FTP_PORT/" ;;
    sftp)
      # The banner, not just an open port: Docker's proxy accepts before the server does.
      nc -w 2 "$ARC_TEST_HOST" "$ARC_TEST_SFTP_PORT" </dev/null | grep -q '^SSH-2.0' ;;
    http)
      curl --silent --fail --max-time 5 "http://$ARC_TEST_HOST:$ARC_TEST_HTTP_PORT/get" ;;
  esac >/dev/null 2>&1
}

# Whether the MongoDB container stopped because its port was taken (exit code 48). Its image
# makes the user on a temporary server, then starts the real one on the same port, which can
# happen before the temporary one has let go of it. Started again, the container finds the
# user made and goes straight to the real server.
port_taken() {
  case "$1" in
    mongodb|mongodb-rs)
      [ "$(docker inspect --format '{{.State.Status}} {{.State.ExitCode}}' "arc-test-$1" 2>/dev/null)" = "exited 48" ] ;;
    *)
      return 1 ;;
  esac
}

bring_up() {
  current "$1" || start "$1" || return 1
  restarted=
  deadline=$(($(date +%s) + wait_seconds))
  until ready "$1"; do
    problem=
    if ! current "$1"; then
      if [ -z "$restarted" ] && port_taken "$1"; then
        restarted=yes
        echo "test-services: $1 stopped because its port was still taken; starting it again" >&2
        docker start "arc-test-$1" >/dev/null && continue
      fi
      problem="stopped"
    elif [ "$(date +%s)" -ge "$deadline" ]; then
      problem="did not answer within ${wait_seconds}s"
    fi
    if [ -n "$problem" ]; then
      echo "test-services: $1 $problem; its log ends:" >&2
      docker logs --tail 20 "arc-test-$1" >&2 || true
      return 1
    fi
    sleep 1
  done
  echo "test-services: $1 is ready"
}

case "${1:-}" in
  up)
    docker build --quiet --tag "$files_image" --build-arg BASE="$ARC_TEST_FILES_BASE" \
      "$services/files" >/dev/null
    # All at once: MySQL alone takes most of the wait.
    pids=
    for name in $names; do
      bring_up "$name" &
      pids="$pids $!"
    done
    failed=0
    for pid in $pids; do
      wait "$pid" || failed=1
    done
    exit "$failed"
    ;;
  down)
    for name in $names; do
      docker rm --force --volumes "arc-test-$name" >/dev/null
    done
    ;;
  *)
    echo "usage: scripts/test-services.sh up|down" >&2
    exit 64
    ;;
esac
