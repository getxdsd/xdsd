-- 注销单个实例：删详情、删索引、发事件；实例集合空了顺带清理服务名。
--
-- KEYS[1] 实例详情 hash
-- KEYS[2] 服务内实例索引 set
-- KEYS[3] 空间内服务 hash（field = 服务名）
-- KEYS[4] 事件流
--
-- ARGV[1] 派生键的 TTL（秒）
-- ARGV[2] 实例 id
-- ARGV[3] 服务名
--
-- 返回被删掉的详情键数量：1 = 确实删了，0 = 本来就不存在（幂等）。

if redis.replicate_commands then
    redis.replicate_commands()
end

local removed = redis.call('DEL', KEYS[1])
redis.call('SREM', KEYS[2], ARGV[2])

-- 服务下已经没有实例：索引与空间集合里的服务名一起清掉，避免空壳常驻
if redis.call('SCARD', KEYS[2]) == 0 then
    redis.call('DEL', KEYS[2])
    redis.call('HDEL', KEYS[3], ARGV[3])
end

if removed > 0 then
    redis.call(
        'XADD', KEYS[4], 'MAXLEN', '~', 1000, '*',
        'type', 'deregistered',
        'service', ARGV[3],
        'instance', ARGV[2]
    )
    redis.call('EXPIRE', KEYS[4], ARGV[1])
end

return removed
