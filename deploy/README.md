# 部署

Harness Memory 的参考部署产物。核心推荐形态：**单进程 `memoryd --with-worker`**（单写者，
P0 一致性保证），TCP 暴露时必须配置鉴权。

## 形态

| 文件 | 用途 |
|---|---|
| `Dockerfile` | 多阶段构建 `memoryd`/`memory_worker`/`memory_ops`/`memoryd-mcp`，容器内 `--with-worker` |
| `memoryd.service` | systemd 单元（Linux），SIGTERM 优雅停机 + WAL checkpoint |
| `com.harness.memoryd.plist` | launchd agent（macOS） |

## 安全要点（生产必读）

- **TCP 必须鉴权**：`--listen` 时强制 `--auth-token` + `--auth-actor`；token 绑定唯一 actor，
  服务端覆盖客户端 actor，防伪造。Unix socket 可依赖目录权限。
- **加密**：`--features sqlcipher` 构建 + `[sqlite] encryption=true` + keyfile(0600)/env 密钥。
- **限流/配额**：`[security] rate_limit_per_minute`、`max_records_per_scope`。
- **保留期**：`[retention]` 默认 90/30/14/365 天，`retention_sweep` 每日自动执行。
- **审计**：哈希链防篡改，`audit.verify` 校验；建议定期把审计日志外运。

## 快速开始（容器）

```bash
docker build -f deploy/Dockerfile -t harness-memory .
docker run -d --name harness-memory \
  -v harness-data:/data \
  -p 127.0.0.1:7331:7331 \
  -e HARNESS_MEMORY_AUTH_TOKEN=<token> \
  -e HARNESS_MEMORY_AUTH_ACTOR=u1 \
  harness-memory
```

> 容器 CMD 使用 `--listen 0.0.0.0:7331`，因此**必须**提供 token/actor 环境变量，否则拒绝启动。

## 运维

```bash
memory_ops backup  --db /data/memory.db --to /backups/$(date +%F).db
memory_ops check   --db /data/memory.db --repair
memory_ops restore --db /data/memory.db --from /backups/....db --tombstone-log /data/tombstones.log
```
