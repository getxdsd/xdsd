# xdsd

通用 xDS（SotW ADS）控制面：把服务注册信息翻译成 xDS 资源下发给数据面。

> 0.1.0：骨架版本，尚无功能实现。

## 结构

| 路径 | 包名 | 职责 | 发布 |
|---|---|---|---|
| `xdsd-proto` | `xdsd-proto` | 协议定义与生成代码 | crates.io |
| `xdsd-core` | `xdsd-core` | 空间与配置模型、资源生成、ADS 状态机 | 内部 |
| `xdsd-store` | `xdsd-store` | PostgreSQL + Redis | 内部 |
| `xdsd-ctl` | `xdsd-ctl` | 控制面进程 | 镜像 |
| `xdsd-rust` | `xdsd` | Rust 客户端 SDK | crates.io |
| `xdsd-cli` | `xdsd-cli` | 命令行 | 镜像 |
| `xdsd-node` | `xdsd` | Node.js 客户端 SDK | npm |

## 构建

```bash
cargo check --workspace
cargo test --workspace
```

## 许可

MIT OR Apache-2.0
