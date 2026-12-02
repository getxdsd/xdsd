-- 注册 / 心跳续约。详情、TTL、索引、事件在一条脚本里完成。
--
-- KEYS[1] 实例详情 hash
-- KEYS[2] 服务内实例索引 set
-- KEYS[3] 空间内服务 hash（field = 服务名，value = 服务 id）
-- KEYS[4] 事件流
--
-- ARGV[1] 实例详情的 TTL（毫秒）
-- ARGV[2] 派生键的 TTL（秒）：服务名集合与事件流都是纯派生数据，长期没有实例
--         在跑就该释放，不能永久占着
-- ARGV[3] 实例 id
-- ARGV[4] 服务名
-- ARGV[5] 服务 id（写进服务 hash，供记账器按 id 归档）
-- ARGV[6..] 实例详情的 field/value 对
--
-- 返回 1 = 新建，0 = 续约已有实例。

if redis.replicate_commands then
    redis.replicate_commands()
end

-- 空间是否还在服务由控制面按库里的状态判定（`deleting` 的空间在 RPC 入口就被拒），
-- Redis 侧不再维护 drain 标记——同一个语义有两个真相源只会对不上。

local created = redis.call('EXISTS', KEYS[1]) == 0

redis.call('HSET', KEYS[1], unpack(ARGV, 6))
redis.call('PEXPIRE', KEYS[1], ARGV[1])
redis.call('SADD', KEYS[2], ARGV[3])
-- 服务集合带 id：快照要拿它去按 service_id 归档可用性
redis.call('HSET', KEYS[3], ARGV[4], ARGV[5])
-- 每次写入都刷新派生键的存活期：只要还有实例在注册/心跳，它们就一直在
redis.call('EXPIRE', KEYS[3], ARGV[2])

-- 只在首次注册时发事件：心跳续约不发，否则事件流会被打成日志洪水
if created then
    redis.call(
        'XADD', KEYS[4], 'MAXLEN', '~', 1000, '*',
        'type', 'registered',
        'service', ARGV[4],
        'instance', ARGV[3]
    )
    redis.call('EXPIRE', KEYS[4], ARGV[2])
end

return created and 1 or 0
