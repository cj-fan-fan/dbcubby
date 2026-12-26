#!/bin/sh
# Redis Cluster for the integration tests: 3 masters + 3 replicas in one container.
#
# Every node announces 127.0.0.1 and its own port (7001–7006), and those ports are published
# 1:1 on the Mac's 127.0.0.1. So the addresses the nodes report (CLUSTER SLOTS, MOVED) work
# from the Mac as they are, and the nodes reach each other's bus ports (17001–17006) over the
# container's loopback. Throw-away password `dbclient` (requirepass + masterauth).
#
# ANNOUNCE_IP (default 127.0.0.1) changes the announced address: the copy for the SSH tests
# (docker-compose.ssh-tls.yml, `redis-cluster-ssh`) announces its fixed address on `dbnet`,
# which only the SSH server `ssh-internal` can reach.
set -e
PASS=dbclient
IP=${ANNOUNCE_IP:-127.0.0.1}
PORTS="7001 7002 7003 7004 7005 7006"
for p in $PORTS; do
  mkdir -p "/data/$p"
  redis-server --port "$p" --dir "/data/$p" \
    --cluster-enabled yes --cluster-config-file nodes.conf --cluster-node-timeout 3000 \
    --cluster-announce-ip "$IP" \
    --requirepass "$PASS" --masterauth "$PASS" \
    --protected-mode no --save "" --appendonly no &
done
for p in $PORTS; do
  until redis-cli -p "$p" -a "$PASS" --no-auth-warning ping >/dev/null 2>&1; do sleep 0.2; done
done
# First start only (a restarted container keeps nodes.conf and rejoins by itself).
if [ "$(redis-cli -p 7001 -a "$PASS" --no-auth-warning cluster info | tr -d '\r' | grep cluster_known_nodes | cut -d: -f2)" = "1" ]; then
  redis-cli -a "$PASS" --no-auth-warning --cluster create \
    "$IP:7001" "$IP:7002" "$IP:7003" "$IP:7004" "$IP:7005" "$IP:7006" \
    --cluster-replicas 1 --cluster-yes
fi
wait
