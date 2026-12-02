-- 心跳续期：只续 TTL 并补回索引，不重写详情、不发事件。
--
-- KEYS[1] 实例详情 hash
-- KEYS[2] 服务内实例索引 set
-- KEYS[3] 空间内服务名 set
--
-- ARGV[1] 实例详情的 TTL（毫秒）
-- ARGV[2] 派生键的 TTL（秒）
-- ARGV[3] 实例 id
-- ARGV[4] 服务名
--
-- 返回 1 = 续期成功，0 = 实例已过期（客户端应重新注册）。

if redis.replicate_commands then
    redis.replicate_commands()
end

if redis.call('EXISTS', KEYS[1]) == 0 then
    return 0
end

redis.call('PEXPIRE', KEYS[1], ARGV[1])
redis.call('SADD', KEYS[2], ARGV[3])
-- 服务集合不在这里补：它现在是 hash（field = 服务名，value = 服务 id），
-- 而心跳只带服务名、不带 id。服务集合由 Register 写、由 Deregister 在索引空时删，
-- 心跳能续上实例说明它本来就在，不需要重修那条记录


return 1
