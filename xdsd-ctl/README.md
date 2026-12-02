# xdsd-ctl

xdsd 控制面进程。

| 面 | 默认端口 | 开关 |
|---|---|---|
| gRPC（ADS + Registry） | 15000 | 常开 |
| 管理 HTTP API | 15001 | 常开 |
| 指标 + 徽章（`/metrics`、`/badge/*`） | 9100 | 常开 |
| 内嵌 Web UI + `/ws` | 15001（同管理） | `--ui` |

```bash
xdsd-ctl          # gRPC + 管理 API + 指标
xdsd-ctl --ui     # 额外挂载内嵌 Web UI 与 /ws
xdsd ctl --ui     # 等价写法（xdsd 转调 xdsd-ctl）
```

许可：MIT OR Apache-2.0
