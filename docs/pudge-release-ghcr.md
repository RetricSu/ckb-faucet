# Pudge 正式镜像发布与 GitHub Container Registry（GHCR）接入指南

本文档说明如何构建**正式 Pudge 双资产水龙头镜像**、发布到 GitHub Container Registry，并在部署机直接拉取运行。默认 release 构建只包含真实 Pudge 路径（无 `local-mock`）；生产部署、域名切流和线上热钱包操作仍需部署方另行授权。

## 1. 镜像坐标与交付物

- **GHCR 镜像**：`ghcr.io/retricsu/ckb-faucet`
- **首发版本**：`v0.1.0`（与 `faucet/Cargo.toml` 的 `version = "0.1.0"` 对齐）
- **支持架构**：`linux/amd64`、`linux/arm64`（Docker Buildx 多架构 manifest）
- **标签约定**（仅接受 Docker 安全的 SemVer `vX.Y.Z[-prerelease]`，长度 ≤128，不接受含 `+` 的构建元数据）：
  - `v0.1.0`：正式版本标签（约定不覆盖；本地脚本 `--push` 推送前会检查远端同名标签并拒绝覆盖，除非显式加 `--force-retag`）
  - `latest`：最近一次稳定版发布（预发布与留空版本的 sha 快照均不移动它）
  - `sha-<7位短哈希>`：对应源码提交的构建
  - `@sha256:<digest>`：内容寻址的不可变摘要，**生产切流必须钉死摘要**（工作流重复以同名 `version` 手动触发会覆盖同名 tag）

| 路径 | 作用 |
| --- | --- |
| `faucet/Dockerfile` | 多阶段 release 构建（`cargo build --release --locked`），运行时非 root `10001:10001`；写入 OCI `source` / `version` / `revision` / `created` 标签 |
| `.github/workflows/faucet-release.yml` | 打 tag 或手动触发：先跑默认与 `local-mock` 锁定测试，再用 `GITHUB_TOKEN`（`packages: write`）构建并推送多架构镜像（含 provenance + SBOM + GHA 构建缓存） |
| `faucet/scripts/publish-ghcr.sh` | 本地一键构建并校验正式镜像；加 `--push` 时用带 `write:packages` 的凭据登录 `ghcr.io` 并推送多架构 manifest |
| `faucet/compose.yaml` + `faucet/compose.build.yaml` + `faucet/.env.example` | 默认 `FAUCET_IMAGE=ghcr.io/retricsu/ckb-faucet:v0.1.0`；`compose.yaml` 仅拉取正式镜像，源码构建需显式叠加 `compose.build.yaml` |

## 2. 发布方式 A：GitHub Actions 自动发布（推荐）

合并发布 PR 后，在 `main` 分支的发布提交上打 tag 并推送：

```sh
git switch main && git pull --ff-only
git tag -a v0.1.0 -m "Pudge dual-asset faucet v0.1.0"
git push origin v0.1.0
```

工作流（Actions -> `faucet-release`）执行顺序：

1. **`test` job**：`cargo test --locked --manifest-path faucet/Cargo.toml`（默认 real-only）与 `--features local-mock` 全量测试，任一失败即中止发布。
2. **`publish` job**：校验并规范化版本号（支持 `v0.1.0` 或 `faucet-v0.1.0`）→ QEMU + Buildx → 使用 `${{ secrets.GITHUB_TOKEN }}` 登录 `ghcr.io` → 构建 `linux/amd64,linux/arm64` 并推送 `v0.1.0`、`latest`、`sha-<short>` → 在 Job Summary 输出不可变 digest。

- 也可以在 GitHub 页面手动触发：**Actions -> faucet-release -> Run workflow**。
  - 填入 `version`（如 `v0.1.0`）：校验格式后按正式版本发布并更新 `latest`（预发布版本如 `v0.1.0-rc.1` 不更新 `latest`）。
  - 留空 `version`：只发布 `sha-<short>` 快照，不移动 `latest`。

## 3. 发布方式 B：本地脚本构建与推送（首发备用路径）

**仅本地构建 + 边界校验（不登录、不推送远程）**：

```sh
bash faucet/scripts/publish-ghcr.sh --version v0.1.0
```

脚本会构建 `ghcr.io/retricsu/ckb-faucet:v0.1.0`（稳定版同时打 `:latest` 与 `:sha-<short>` 本地标签），并断言：OCI `version`/`revision`/`source`（https URL）标签正确、`--help` 无 mock 入口、裸启动缺配置以非 0 退出码拒绝。

**推送多架构镜像到 GHCR**：

当前本机 `gh` 登录令牌默认只有 `repo, workflow` 等 scope，**缺少 `write:packages`**，需先授权一次（脚本会在构建前主动检查并拦截）：

```sh
gh auth refresh -h github.com -s write:packages
bash faucet/scripts/publish-ghcr.sh --version v0.1.0 --push
```

或使用独立的 PAT（权限最小化，仅授予目标包的 `write:packages`）：

```sh
GHCR_USER=RetricSu GHCR_TOKEN=<pat-with-write:packages> \
  bash faucet/scripts/publish-ghcr.sh --version v0.1.0 --push
```

安全约束：脚本要求工作区干净（`--push` 一律拒绝未提交改动；仅本地校验构建可加 `--allow-dirty`）；令牌只通过 stdin 传给 `docker login --password-stdin`，且写入临时 `DOCKER_CONFIG` 目录，脚本退出即删除，不污染宿主机 `~/.docker/config.json`。预发布版本（如 `v0.1.0-rc.1`）只推送版本标签与 `sha-<short>`，不会移动 `latest`。

## 4. GHCR 包可见性与拉取权限（重要）

仓库 `RetricSu/ckb-faucet` 当前为 **private**，首次推送到 GHCR 的包默认也是 **Private**。部署前二选一：

1. **公开镜像（推荐）**：GitHub -> Packages -> `ckb-faucet` -> **Package settings** -> 关联仓库 `RetricSu/ckb-faucet` -> Danger Zone -> **Change visibility** 设为 **Public**。之后部署机可匿名 `docker compose pull`。
2. **保持私有**：在部署机用具有 `read:packages` 权限的 PAT 登录：
   ```sh
   echo "<pat-with-read:packages>" | docker login ghcr.io -u <github-user> --password-stdin
   ```

未公开且未登录时执行 `docker compose pull` 会返回 `401 Unauthorized` 或 `403 Forbidden`。

## 5. 部署机拉取正式镜像并启动

```sh
cd faucet
cp .env.example .env
# 1. 编辑 .env 填入 FAUCET_CKB_SECRET_FILE 与 FAUCET_CWBTC_SECRET_FILE（0600）
# 2. 建议将 .env 中的 FAUCET_IMAGE 钉死为发布工作流产出的不可变摘要：
#    FAUCET_IMAGE=ghcr.io/retricsu/ckb-faucet@sha256:<digest>

docker compose pull
docker compose up -d --no-build
curl -fsS http://127.0.0.1:3000/healthz
curl -fsS http://127.0.0.1:3000/api/config
```

- 仅 CKB 单资产：`.env` 中设 `COMPOSE_FILE=compose.yaml`（或 CLI 加 `-f compose.yaml`），只需 `FAUCET_CKB_SECRET_FILE`。
- 真实只接单/停发：`.env` 中设 `FAUCET_NO_SENDER=true` 后 `docker compose up -d --no-build`。
- **正式镜像与源码构建隔离**：`compose.yaml` 只声明 `image:`，不包含 `build:`。`docker compose pull && docker compose up -d --no-build` 只使用 GHCR 预构建镜像，拉取失败会直接报错退出，**不会静默回退为本地源码构建**。注意：不带 `-f compose.build.yaml` 的 `docker compose up --build -d` 会被 Compose 静默忽略 `--build` 而直接运行远程镜像；开发/联调从源码构建必须显式叠加：`docker compose -f compose.yaml -f compose.build.yaml up --build -d`（双资产再加 `-f compose.dual-asset.yaml`，本地默认标记为 `${FAUCET_LOCAL_IMAGE:-pudge-faucet:local}`，不覆盖已拉取的 GHCR 标签或 digest）。密钥挂载、Linux `chown 10001:10001`、持久卷与单发送器约束见 [faucet/README.md](../faucet/README.md)。

## 6. 升级与回滚

- **升级**：更新 `.env` 中的 `FAUCET_IMAGE` 为新版本或新 digest，执行 `docker compose pull && docker compose up -d --no-build`（保持同一命名卷）。
- **回滚**：将 `FAUCET_IMAGE` 改回上一版 digest，`docker compose up -d --no-build` 重启。**数据库迁移只前进不回滚**：跨含新迁移的版本回滚前，必须先做 WAL 安全备份并核对迁移兼容性（见 [faucet/README.md](../faucet/README.md) §4 与 `docs/architecture.md` §6–§7）。备份应在停服后或使用 SQLite 在线 `.backup`（不要直接 `cp` 运行中的 `.db` 而遗漏 `-wal`）：
  ```sh
  docker compose stop faucet
  mkdir -p backups
  docker run --rm -v "${FAUCET_VOLUME_NAME:-pudge-faucet-data}:/data:ro" \
    -v "$PWD/backups:/backup" alpine:3.20 sh -c \
    'apk add --no-cache sqlite >/dev/null && sqlite3 /data/pudge-dual.db ".backup /backup/pudge-dual-$(date +%F).db"'
  ```
  （也可在宿主机安装 sqlite3 后对挂载卷执行同一 `.backup` 命令；恢复前保持 `FAUCET_NO_SENDER=true` 并核对在途批次。）

## 7. 本次接入验证边界

- 已在 macOS arm64 / Docker Desktop 29.2.0 实测：`publish-ghcr.sh --version v0.1.0` 本地构建、OCI 标签断言、real-only 边界校验，以及完整 8 步离线容器验收 `bash faucet/scripts/verify-container-dual-asset.sh`（默认与 `local-mock` 锁定测试、双资产领取至 `confirmed`、幂等/409、重启不重发、仅 CKB+停发、钱包隔离、无凭据扫描）。
- 未在本工作树直接执行远程 GHCR 推送：当前 `gh` 令牌缺少 `write:packages` scope，且对外发布镜像属于部署方授权动作。工作流文件已通过 YAML 解析与只读评审，实际 GitHub 云端多架构构建在推送 `v0.1.0` tag 或手动触发时执行。
