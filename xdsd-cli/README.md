# xdsd-cli

xdsd 命令行入口。

`xdsd <name> [args...]` 转调 `xdsd-<name>`（先找同目录，再找 PATH），例如 `xdsd ctl --ui`。

```bash
xdsd ctl --ui                     # 启动控制面
xdsd config set registry <url>    # 指定服务端
xdsd login                        # 登录，取得令牌
xdsd group list                   # 管理资源
```

许可：MIT OR Apache-2.0
