#!/bin/sh
# PgBouncer in transaction mode in front of the `postgres` service, for tests of the
# transaction-pool mode (1.11.0): like Supabase's shared pooler on 6543, no named prepared
# statements survive between transactions (max_prepared_statements = 0).
set -e
command -v pgbouncer >/dev/null || apk add --no-cache pgbouncer >/dev/null
mkdir -p /etc/pgbouncer
cat > /etc/pgbouncer/pgbouncer.ini <<'INI'
[databases]
* = host=postgres port=5432

[pgbouncer]
listen_addr = 0.0.0.0
listen_port = 6432
auth_type = scram-sha-256
auth_file = /etc/pgbouncer/userlist.txt
pool_mode = transaction
max_prepared_statements = 0
default_pool_size = 4
max_client_conn = 200
ignore_startup_parameters = extra_float_digits,options
server_tls_sslmode = disable
INI
# Throw-away test password, the same as the postgres service's.
echo '"dbclient" "dbclient"' > /etc/pgbouncer/userlist.txt
id pgbouncer >/dev/null 2>&1 || adduser -D -H -s /sbin/nologin pgbouncer
chown -R pgbouncer /etc/pgbouncer 2>/dev/null || true
exec su -s /bin/sh pgbouncer -c 'pgbouncer /etc/pgbouncer/pgbouncer.ini'
