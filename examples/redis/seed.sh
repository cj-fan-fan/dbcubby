#!/bin/sh
# Redis sample data. docker-compose runs this once Redis is healthy (service `redis-seed`).
# It does nothing when the marker key `sample:loaded` exists, so `docker compose up` never
# overwrites what you changed; `docker compose down -v` starts over. To load it again by
# hand (FLUSHALL first, then):
#   docker compose run --rm redis-seed
#
# db0: every value type, keys grouped by ":" up to six levels deep, a hash with 10,000
#      fields, a list / set / sorted set with thousands of members, a stream, binary values,
#      keys with a TTL, CJK keys.
# db1, db2: a few keys each. db3–db15: empty.
set -e
HOST=${REDIS_HOST:-redis}
cli() { redis-cli -h "$HOST" "$@"; }

if [ "$(cli -n 0 EXISTS sample:loaded)" = "1" ]; then
  echo "redis sample data already loaded (delete sample:loaded to reload)"
  exit 0
fi

cli -n 0 <<'EOF' >/dev/null
SET app:config:limits "{\"maxUploadMb\":25,\"rateLimit\":{\"perMinute\":120,\"burst\":40},\"regions\":[\"ap-southeast-2\",\"eu-west-1\"],\"maintenance\":false}"
HSET app:config:feature-flags new-checkout on dark-mode on beta-search off 推荐算法 v2
SET app:config:welcome-message "欢迎光临 👋 Welcome!"
SET app:version 3.14.1
SET cache:page:/home "<!doctype html><html><head><title>Home</title></head><body><h1>Hello</h1></body></html>"
SET cache:weather:sydney "{\"tempC\":21.5,\"sky\":\"clear\"}" EX 86400
SET session:9f3a1c7e "{\"userId\":1001,\"roles\":[\"admin\"]}" EX 604800
SET session:0b44d2aa "{\"userId\":1002,\"roles\":[]}" EX 172800
SET otp:+61400000000 482913 EX 900
SET ratelimit:api:203.0.113.7 17 EX 3600
SET lock:report:monthly worker-3 PX 2592000000
SET stats:visits:2024-05-01 18234
SET stats:visits:2024-05-02 20117
SET stats:visits:2024-05-03 19876
SET counter:orders 5000
SET bin:avatar:1001 "\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x10\x00\x00\x00\x10\x08\x06\x00\x00\x00\x1f\xf3\xffa"
SET bin:protobuf:order:1 "\x08\x96\x01\x12\x07SO-0001\x1a\x03AUD\x20\xe8\x07\xff\xfe"
SET "text with spaces" "keys can contain spaces"
HSET 用户:张三:资料 姓名 张三 城市 上海 邮箱 zhangsan@example.com 简介 "喜欢咖啡和 Rust ☕"
SET 用户:张三:积分 1280
SET a:b:c:d:e:leaf "six levels deep"
SET a:b:c:sibling "three levels"
LPUSH queue:emails:failed "{\"to\":\"x@example.com\",\"error\":\"mailbox full\"}"
EOF

# Larger keys with Lua loops (fast, one round trip each).
cli -n 0 EVAL "
for i = 1, 50 do
  local id = 1000 + i
  redis.call('HSET', 'app:user:' .. id .. ':profile', 'name', 'User ' .. id, 'email', 'user' .. id .. '@example.com',
    'city', ({'Sydney', '上海', 'Paris', 'Berlin'})[i % 4 + 1], 'createdAt', '2024-0' .. (i % 9 + 1) .. '-15T10:00:00Z')
  redis.call('SADD', 'app:user:' .. id .. ':roles', 'reader', i % 5 == 0 and 'admin' or 'writer')
  redis.call('RPUSH', 'app:user:' .. id .. ':cart', 'SKU-000' .. (i % 9 + 1), 'SKU-01' .. (i % 90 + 10))
end
for i = 1, 300 do
  redis.call('SET', string.format('cache:product:SKU-%04d', i),
    string.format('{\"sku\":\"SKU-%04d\",\"price\":%d.%02d,\"stock\":%d}', i, i % 400, i % 100, (i * 37) % 500))
end
for i = 1, 120 do
  redis.call('RPUSH', 'queue:emails:pending', string.format('{\"id\":%d,\"to\":\"user%d@example.com\",\"template\":\"order-shipped\"}', i, i))
end
for i = 1, 100 do
  redis.call('ZADD', 'leaderboard:2024:weekly', (i * 7919) % 10000 + 0.5, 'player:' .. i)
end
for i = 1, 200 do
  redis.call('XADD', 'stream:orders', '*', 'orderNo', string.format('SO-%06d', i), 'status', ({'paid', 'shipped', 'delivered'})[i % 3 + 1], 'total', string.format('%d.%02d', i * 3 % 500, i % 100))
end
for i = 1, 10000 do
  redis.call('HSET', 'big:hash', string.format('field:%05d', i), 'value ' .. i)
end
for i = 1, 20000 do
  redis.call('RPUSH', 'big:list', 'item ' .. i)
end
for i = 1, 5000 do
  redis.call('SADD', 'big:set', 'member:' .. i)
  redis.call('ZADD', 'big:zset', i * 1.25, 'member:' .. i)
end
return 'ok'
" 0 >/dev/null

cli -n 1 <<'EOF' >/dev/null
SET jobs:last-run "2024-05-01T03:00:00Z"
HSET jobs:nightly-report schedule "0 3 * * *" owner ops enabled 1
LPUSH jobs:queue job-3 job-2 job-1
EOF

cli -n 2 <<'EOF' >/dev/null
SET feature:legacy-ui off
SADD feature:allowlist alice bob carol
EOF

cli -n 0 SET sample:loaded "$(date -u +%Y-%m-%dT%H:%M:%SZ)" >/dev/null
echo "redis sample data loaded: db0 $(cli -n 0 DBSIZE) keys, db1 $(cli -n 1 DBSIZE), db2 $(cli -n 2 DBSIZE)"
