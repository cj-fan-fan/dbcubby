#!/bin/sh
# Redis Sentinel for the integration tests: master 6390, replica 6391, sentinels 26379–26381,
# all in one container, all announcing 127.0.0.1 with ports published 1:1 on the Mac. The
# master name is `dbclient-master`. Throw-away passwords: data nodes `dbclient`, sentinels
# `sentinelpw`.
#
# ANNOUNCE_IP (default 127.0.0.1) changes the announced address: the copy for the SSH tests
# (docker-compose.ssh-tls.yml, `redis-sentinel-ssh`) announces its fixed address on `dbnet`,
# which only the SSH server `ssh-internal` can reach.
set -e
PASS=dbclient
IP=${ANNOUNCE_IP:-127.0.0.1}
SPASS=sentinelpw
mkdir -p /data
# After a failover the sentinels' files name the new master; a restarted container keeps it.
MASTER=6390
if [ -f /data/sentinel-26379.conf ]; then
  MASTER=$(grep '^sentinel monitor dbclient-master' /data/sentinel-26379.conf | awk '{print $5}')
fi
for p in 6390 6391; do
  if [ "$p" = "$MASTER" ]; then ROLE=""; else ROLE="--replicaof $IP $MASTER"; fi
  # shellcheck disable=SC2086
  redis-server --port "$p" --requirepass "$PASS" --masterauth "$PASS" $ROLE \
    --replica-announce-ip "$IP" --protected-mode no --save "" --appendonly no &
done
for p in 6390 6391; do
  until redis-cli -p "$p" -a "$PASS" --no-auth-warning ping >/dev/null 2>&1; do sleep 0.2; done
done
for p in 26379 26380 26381; do
  # Sentinels rewrite their config file (failovers, other sentinels): one writable copy each.
  if [ ! -f "/data/sentinel-$p.conf" ]; then
    cat > "/data/sentinel-$p.conf" <<CONF
port $p
protected-mode no
sentinel announce-ip $IP
requirepass $SPASS
sentinel sentinel-pass $SPASS
sentinel monitor dbclient-master $IP 6390 2
sentinel auth-pass dbclient-master $PASS
sentinel down-after-milliseconds dbclient-master 3000
sentinel failover-timeout dbclient-master 10000
sentinel parallel-syncs dbclient-master 1
CONF
  fi
  redis-sentinel "/data/sentinel-$p.conf" &
done
wait
