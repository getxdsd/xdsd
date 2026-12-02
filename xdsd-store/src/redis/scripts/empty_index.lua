-- 清掉一个空的服务索引，并把服务名从空间集合里摘掉。
--
-- 快照构建时会剔除「详情键已过期但索引里还留着」的实例 id；全部剔除之后，
-- 这个服务的索引就空了。空集合的键不会自己消失（set 不设 TTL），所以在这里
-- 补一步清理——与 deregister 脚本里的清理口径一致。
--
-- 用脚本而不是在快照构建里 SREM + DEL：判断「空了」与删除必须原子，否则
-- 并发的 Register 刚 SADD 进来的实例会被连带删掉，实例就从拓扑里消失
-- （虽然下一次心跳会补回来，但那是自愈不是正确）。
--
-- KEYS[1] 服务内实例索引 set
-- KEYS[2] 空间内服务 hash（field = 服务名）
--
-- ARGV[1] 服务名
--
-- 返回 1 = 清理了，0 = 索引非空，没动。

if redis.replicate_commands then
    redis.replicate_commands()
end

if redis.call('SCARD', KEYS[1]) > 0 then
    return 0
end

redis.call('DEL', KEYS[1])
redis.call('HDEL', KEYS[2], ARGV[1])

return 1
