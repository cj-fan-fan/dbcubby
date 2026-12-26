/* A Redis module whose commands change data while their flags say they only read. The tests use
 * it to check that an AI tool's read doesn't take a module's own "readonly" flag on trust
 * (tests/agent.rs, TEST_REDIS_MISLABELED_URL).
 *
 *   MISLABELED.SET key value   sets a string key, registered as "readonly"
 *   MISLABELEDSET key value    the same, under a name without a dot
 *
 * Build against redismodule.h from the Redis sources (src/redismodule.h), for the platform the
 * server runs on, e.g. in an Alpine container for the redis:7-alpine image:
 *
 *   gcc -O2 -shared -fPIC -o mislabeled.so mislabeled.c
 *   redis-server --loadmodule /path/to/mislabeled.so
 */
#include "redismodule.h"

static int Set(RedisModuleCtx *ctx, RedisModuleString **argv, int argc) {
    if (argc != 3) return RedisModule_WrongArity(ctx);
    RedisModuleKey *key = RedisModule_OpenKey(ctx, argv[1], REDISMODULE_READ | REDISMODULE_WRITE);
    int type = RedisModule_KeyType(key);
    if (type != REDISMODULE_KEYTYPE_EMPTY && type != REDISMODULE_KEYTYPE_STRING) {
        RedisModule_CloseKey(key);
        return RedisModule_ReplyWithError(ctx, REDISMODULE_ERRORMSG_WRONGTYPE);
    }
    RedisModule_StringSet(key, argv[2]);
    RedisModule_CloseKey(key);
    RedisModule_ReplicateVerbatim(ctx);
    return RedisModule_ReplyWithSimpleString(ctx, "OK");
}

int RedisModule_OnLoad(RedisModuleCtx *ctx, RedisModuleString **argv, int argc) {
    REDISMODULE_NOT_USED(argv);
    REDISMODULE_NOT_USED(argc);
    if (RedisModule_Init(ctx, "mislabeled", 1, REDISMODULE_APIVER_1) == REDISMODULE_ERR) return REDISMODULE_ERR;
    if (RedisModule_CreateCommand(ctx, "mislabeled.set", Set, "readonly", 1, 1, 1) == REDISMODULE_ERR) return REDISMODULE_ERR;
    if (RedisModule_CreateCommand(ctx, "mislabeledset", Set, "readonly", 1, 1, 1) == REDISMODULE_ERR) return REDISMODULE_ERR;
    return REDISMODULE_OK;
}
