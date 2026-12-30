# Pudge 正式镜像发布与 GitHub Container Registry（GHCR）接入指南

本文档说明如何构建**正式 Pudge 双资产水龙头镜像**、发布到 GitHub Container Registry，并在部署机直接拉取运行。默认 release 构建只包含真实 Pudge 路径（无 `local-mock`）；生产部署、域名切流和线上热钱包操作仍需部署方另行授权。

## 1. 镜像坐标与交付物

服务和[运维工具](faucet-ops-cli.md)分别发布到 `ghcr.io/ckb-devrel/ckb-faucet` 与 `ghcr.io/ckb-devrel/ckb-faucet-ops`。两者的版本和源码提交一致，各有自己的 digest。

- **已发布的部署默认版本**：`ghcr.io/ckb-devrel/ckb-faucet:v0.1.10` 和 `ghcr.io/ckb-devrel/ckb-faucet-ops:v0.1.10`（均已公开，可匿名拉取）。
- **当前版本**：`v0.1.10`（与 `faucet/Cargo.toml` 的版本一致）。生产环境建议用 `FAUCET_IMAGE` 与 `FAUCET_OPS_IMAGE` 固定到以下已核验 digest：
  - 服务镜像：`sha256:441fa0a10d2dcf4f9fa1aa87f2a595486538dd3e1de6186f629459b62ef64ba9`
  - 运维镜像：`sha256:0945d4b50fb11d69374dbfcfaec041004117ed63d39214cb292cffdf5c0ba83f`
- **下一次发版**：需先同步提升 `faucet/Cargo.toml` 与发布门禁中的目标标签版本，再从 `main` 推送新的附注标签。
- **当前发行架构**：`linux/amd64`，OCI index 保留 provenance 和 SBOM。已发布的 `v0.1.2` 仍提供 `linux/amd64` 和 `linux/arm64`。
- **标签约定**（发布门禁仅放行规范 `v0.1.10`，不再接受 `faucet-v0.1.10`、预发布或其他版本号）：
  - `v0.1.10`：正式版本标签，**只允许创建一次，拒绝覆盖**；若远端已存在同名标签，或无法可靠确认同名标签不存在（401/403/网络/TLS 错误等），发布一律中止
  - `sha-<7位短哈希>`：对应源码提交的构建（与 `v0.1.10` 同次推送）
  - `@sha256:<digest>`：内容寻址的不可变摘要，**生产切流必须钉死摘要**
  - ~~`latest`~~：**发布流程不创建、不更新 `:latest`**（本地构建与 CI 推送均移除该标签）

| 路径 | 作用 |
| --- | --- |
| `faucet/Dockerfile` | 多阶段 release 构建（`cargo build --release --locked`），运行时非 root `10001:10001`；写入 OCI `source` / `version` / `revision` / `created` 标签 |
| `.github/workflows/faucet-release.yml` | **唯一发布入口**：由推送与版本配置一致的规范附注标签触发；依次执行锁定测试 → 发布门禁 → 构建 `linux/amd64` 并按不可变 digest 暂存 → 校验 manifest/config/layer digest 与运行时 → 提升已验证 digest 为正式标签并复核 → 上传制品证据 |
| `faucet/scripts/verify-release-gate.sh` | 共享发布门禁：校验发布入口（仅 `push` + 规范 `v0.1.10`）、`faucet/Cargo.toml` 版本、干净工作区、真实远端附注 tag 对象（经 `--tag-ref` 指向的隔离 ref 核验，不信任可能被 checkout 重写的 runner 本地 tag）、`HEAD == tag^{commit} == github.sha` 且位于 `origin/main`、远端同名标签确认不存在 |
| `faucet/scripts/check-ghcr-tag-absent.sh` | 远端标签不存在性检查（fail-closed）：仅在注册表明确返回 `not found` / `manifest unknown` 时放行；同名标签已存在或鉴权/网络失败均拒绝推送 |
| `faucet/scripts/verify-release-image.sh` | 对按不可变 digest 拉取的正式制品执行 OCI 元数据、`RepoDigests` 绑定、real-only（无 mock 入口）、裸启动/缺失密钥拒绝启动，以及 loopback `pudge_stub` 实模式启动健康检查 |
| `faucet/scripts/verify_ghcr_manifest.py` | 两阶段制品身份核验：`--phase stage` 校验 index 仅包含一个 `linux/amd64` 可运行镜像，记录 index/manifest/config/layer digest 和 OCI 标签，并确认新版本标签尚不存在；`--phase publish` 核对正式标签与 stage 证据中的 digest 一致，确认 `:latest` 未指向发布 digest |
| `faucet/scripts/promote-ghcr-release.sh` | 提升已验证的不可变 digest：复检 stage 证据与 `v0.1.10` 缺席后，用 `imagetools create` 将同一 manifest 字节提升为 `v0.1.10` 与 `sha-<short>`（不重新构建、不触碰 `latest`），并做 publish 阶段绑定复核 |
| `faucet/scripts/publish-ghcr.sh` | **仅本地**构建并校验正式候选镜像（不登录、不推送远程、不打 `:latest`）；`--push` / `--force-retag` / `--no-latest` 均直接拒绝 |
| `faucet/scripts/test-release-gate.sh` | 离线合成自测：用 loopback mock OCI registry + 真实 `imagetools inspect` 覆盖成功路径、验证失败、同名版本、鉴权失败及禁止 `latest`/旁路 |

## 2. 唯一发布路径：GitHub Actions 标签触发

首次向组织发布前，确认 `ckb-devrel` 的包创建策略允许发布。如果组织下已有同名包，为 `ckb-devrel/ckb-faucet` 的 Actions 授予相应的包访问权限。转移前已克隆的工作区可以用 `git remote set-url origin https://github.com/ckb-devrel/ckb-faucet.git` 更新远端地址。

要复用发布构建缓存，合并后先在 `main` 对应提交的 `faucet-test` 运行中，确认 `Release image (amd64)` 已完成 GitHub Actions 缓存导出，再推送发布标签。PR 的缓存只在 PR 内可用，正式发布遇到缓存未命中时会重新编译。

合并发布 PR 后，在 `main` 分支的发布提交上打**附注标签（annotated tag）**并推送：

```sh
git switch main && git pull --ff-only
git tag -a v0.1.10 -m "Pudge dual-asset faucet v0.1.10"
git push origin v0.1.10
```

工作流（Actions -> `faucet-release`）执行顺序：

1. **`test` job**（`permissions: contents: read`，无 `packages` 权限）：`cargo test --locked --manifest-path faucet/Cargo.toml`（默认 real-only）与 `--features local-mock` 全量测试，任一失败即中止发布。
2. **`gate` job**（`permissions: contents: read, packages: read`，只读无写权限）：拉取完整历史 → 使用 checkout 凭据拉取最新 `origin/main` 与真实远端标签对象到隔离 ref `refs/faucet-release-gate/tags/v0.1.10`（随后立即 `git config --unset-all` 移除凭据）→ 使用 `GITHUB_TOKEN` 登录 `ghcr.io` → 运行 `verify-release-gate.sh --tag-ref refs/faucet-release-gate/tags/v0.1.10 --require-annotated-tag --check-remote`，校验：
   - 事件必须是 `push`，完整 ref 等于 `refs/tags/v0.1.10` 且标签名严格等于 `v0.1.10`（`workflow_dispatch` 已从触发器中移除，无法手动触发）；
   - `cargo metadata` 读取的 `faucet/Cargo.toml` 版本为 `0.1.10`，与 `v0.1.10` 完全一致；
   - 工作区干净；隔离 ref 中的真实远端标签对象类型必须是 `tag`（附注标签），且解引用到提交（拒绝轻量标签或指向 blob/tree 的标签），`HEAD == v0.1.10^{commit} == github.sha`，且该提交是 `origin/main` 的祖先；
   - 以只读权限查询远端 `ghcr.io/<owner>/ckb-faucet:v0.1.10` 确认不存在：包尚不存在时 GHCR 返回 `not found` / `MANIFEST_UNKNOWN` 放行；包已存在（含私有包）时可读 manifest 并拒绝覆盖；任何 401/403/鉴权/网络错误一律失败关闭，绝不视为不存在。
3. **`publish` job**（唯一持有 `permissions: contents: read, packages: write` 的 job；两阶段不可变制品发布，禁止“本地预检 A、重新构建推送 B”）：
   - 前置复检：先完成 GHCR 登录，再重新拉取 `origin/main` 与远端标签对象到隔离 ref，运行 `verify-release-gate.sh --event push --tag-ref refs/faucet-release-gate/tags/v0.1.10 --require-annotated-tag --check-remote` 以写权限复核提交、真实附注标签与远端同名标签缺席（若 `gate` 只读查询受私有包策略限制失败关闭，此处亦须在写入前以 `packages: write` 明确确认缺席，401/403 绝不放行）；
   - 串行并发锁：`concurrency.group = faucet-release-<ref>` 且 `cancel-in-progress: false`，重跑或并发触发排队执行，并在暂存前、提升前复查远端同名标签，杜绝覆盖；
   - **阶段 1：按 digest 暂存制品**：原生构建 `linux/amd64`，使用 `--output type=image,name=...,push=true,push-by-digest=true` **按不可变 digest 推送**，附 provenance 和 SBOM；
   - **阶段 2：写入正式版本前验证将被发布的不可变制品**：
     - 运行 `verify_ghcr_manifest.py --phase stage`，校验注册表 index digest 等于构建 digest，提取 `linux/amd64` 的 manifest/config/layer digest，读取 OCI config 标签并确认正式标签尚不存在，写入 `stage-evidence.json`；
     - 用 `docker pull --platform linux/amd64 "<image>@<manifest_digest>"` 拉回暂存镜像，运行 `verify-release-image.sh --expected-repo-digest ...`，核对 `RepoDigests`、OCI 标签、real-only 与缺密钥拒绝启动行为，并通过 loopback `pudge_stub` 运行实模式启动冒烟；
     - 使用 `Dockerfile.ops` 构建并按 digest 暂存运维镜像，复用相同的 manifest 校验，通过 `verify-ops-image.sh` 检查非 root 用户、只读盘点工具及证据卷。运维镜像的证据文件为 `ops-stage-evidence.json` 和 `ops-release-evidence.json`。
   - 两个镜像均通过检查后先提升运维镜像，再提升服务镜像。跨包写入无法原子完成，若仅一个标签成功，暂停部署并核对两个包的摘要和 Actions 日志。保留已发布标签，按新版本重新走发布流程。
   - **阶段 3：提升已验证 digest**：`promote-ghcr-release.sh` 先在 `imagetools create` 之前校验输入 `stage-evidence.json` 存在且与临时重检结果的 digest/revision/逐平台 manifest/config/layer digest 完全一致，并再次确认 `v0.1.10` 缺席后，执行 `docker buildx imagetools create -t <image>:v0.1.10 -t <image>:sha-<short> <image>@<digest>`，**不重新构建**，将同一 manifest 字节提升为正式标签（**不创建/更新 `latest`**）；
   - **阶段 4：绑定复核与制品证据**：运行 `verify_ghcr_manifest.py --phase publish --stage-evidence stage-evidence.json`，确认正式标签指向已验证 digest，且 `linux/amd64` 的 manifest/config/layer digest 与暂存记录逐项一致。最终上传 `stage-evidence.json` 与 `release-evidence.json` 为 Actions Artifact（保留 90 天）。

## 3. 本地脚本：仅构建与预检（禁止本地推送）

发布门禁禁止通过本地脚本绕过 CI 直接推送或覆盖镜像；`publish-ghcr.sh` 只执行本地构建和与 CI 一致的镜像预检：

```sh
bash faucet/scripts/publish-ghcr.sh --version v0.1.10
```

脚本行为：

- 调用 `verify-release-gate.sh --event local-check` 校验 Cargo 版本与源码状态（若本地 `refs/tags/v0.1.10` 已存在，则同时校验 `HEAD == tag^{commit}` 及 `origin/main` 祖先关系）；仅本地联调可加 `--allow-dirty`，该参数对发布事件一律无效。
- 只构建本地单架构镜像并打 `ghcr.io/ckb-devrel/ckb-faucet:v0.1.10` 与 `:sha-<short>` 两个本地标签，**不再创建或更新 `:latest`**。
- 运行 `verify-release-image.sh`（含 loopback `pudge_stub` 实模式启动冒烟；无 Rust 工具链的最小环境可显式加 `--skip-startup-smoke` 仅做 OCI + 缺密钥拒绝启动检查）。
- 传入 `--push`、`--force-retag` 或 `--no-latest` 会以退出码 2 直接拒绝。

离线自测发布门禁（无需 GHCR 凭据、不访问外网）。完整的 workflow 结构断言需要在运行脚本的 Python 环境安装 PyYAML，缺失时脚本会提示仅执行基础文本检查。

```sh
bash faucet/scripts/test-release-gate.sh
```

## 4. GHCR 包可见性与拉取权限（重要）

当前 `ckb-devrel` 下的 `ckb-faucet:v0.1.10` 与 `ckb-faucet-ops:v0.1.10` 已设为 **Public**，可直接匿名拉取。未来新建 GHCR 容器包首次推送时默认为 **Private**，届时按以下方式处理：

1. **公开镜像（推荐）**：在 `ckb-devrel` 的 Packages 页面分别打开 `ckb-faucet` 和 `ckb-faucet-ops` 的 **Package settings**，核对关联仓库为 `ckb-devrel/ckb-faucet`，在 **Change visibility** 设为 **Public**。之后部署机可匿名拉取。
2. **保持私有**：在部署机用具有 `read:packages` 权限的 PAT 登录：
   ```sh
   echo "<pat-with-read:packages>" | docker login ghcr.io -u <github-user> --password-stdin
   ```

未公开且未登录时执行 `docker compose pull` 会返回 `401 Unauthorized` 或 `403 Forbidden`。

## 5. 部署机拉取正式镜像并启动

Kubernetes 部署使用同一套 GHCR 镜像，参照 [Kubernetes 接入指南](kubernetes-deployment.md) 设置 Pod 和拉取权限。

```sh
cd faucet
cp .env.example .env
# 1. 编辑 .env 填入 FAUCET_CKB_SECRET_FILE 与 FAUCET_CWBTC_SECRET_FILE（0600）
# 2. 生产环境建议将 .env 中的地址固定到各自的已发布摘要（当前值见第 1 节）：
#    FAUCET_IMAGE=ghcr.io/ckb-devrel/ckb-faucet@sha256:<服务镜像摘要>
#    FAUCET_OPS_IMAGE=ghcr.io/ckb-devrel/ckb-faucet-ops@sha256:<运维镜像摘要>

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

## 7. 首发门禁验证边界与复核记录

### 历史验证记录（v0.1.0 阶段，task_100a3ac49d / task_8551700ac1）

> 以下命令与计数对应 v0.1.0 阶段的历史验证快照；当前版本的发布命令见第 1～3 章。

- 已在 macOS arm64 / Docker Desktop 29.2.0 实测：
  - `bash faucet/scripts/test-release-gate.sh`：当时 41 项离线合成检查全部通过（覆盖成功路径、Cargo/提交/入口校验失败、同名版本拒绝、401/403/超时失败关闭、跨域 307 重定向剥离凭据、禁止 `:latest` 与本地推送/手动触发旁路、Linux 等效 GNU stat/docker0 网关/密钥属主冒烟分支，以及不可变 digest 暂存 → 逐平台 manifest/config/layer digest 绑定 → `imagetools create` 提升；在 arm64 制品篡改、publish digest 不一致或运行时预检失败时断言正式标签未被写入）。
  - 历史候选构建 `publish-ghcr.sh --version v0.1.0` 通过（v0.1.1 门禁已拒绝旧版本号）。
  - 项目验收 `cargo test --offline --locked --manifest-path faucet/Cargo.toml` 通过。
- 历史回归修复（task_8551700ac1）：修复 `test-release-gate.sh` 提升前未生成 stage 证据的中断、`publish` job 复检漏传 `--check-remote` 且位于 GHCR 登录之前的问题，并在当时达到 46 项离线合成检查通过。

### v0.1.1 首发准备：附注标签校验修复与复核收敛（task_e6671b6fd3）

- **根因**：`v0.1.0` 附注标签对象 `5010263e` 指向提交 `9907f589`；run `49084964243` 中 `actions/checkout` 将解引用后的提交写入 runner 本地 `refs/tags/v0.1.0`，旧门禁 `git cat-file -t refs/tags/v0.1.0` 读到 `commit` 而非 `tag`，导致 `gate` 失败、`publish` 跳过。
- **修复**：升版 `faucet` 至 `0.1.1`；`gate` 与 `publish` job 在 `git config --unset-all` 清除凭据之前，从 `origin` 拉取 `+refs/tags/${RELEASE_TAG}:refs/faucet-release-gate/tags/${RELEASE_TAG}`，并通过 `--tag-ref` 传入 `verify-release-gate.sh`；门禁限定 `--tag-ref` 只能为该标签的本地 ref 或 CI 隔离 ref，强制核验对象类型为 `tag`、可解引用为提交、`HEAD == tag^{commit} == github.sha` 且为 `origin/main` 祖先。私有仓库凭据、同名版本拒绝、双架构 staged digest、逐平台运行时验证、最终 promotion 绑定与禁止 `:latest` 全部保留。
- **最小权限收口（经理复核整改）**：移除顶层 `packages: write`，改为按 job 授予——`test` 仅 `contents: read`；`gate` 为 `contents: read + packages: read`（首发包不存在时 GHCR 返回 `MANIFEST_UNKNOWN` 放行，已存在私有包可读 manifest 拒绝覆盖，401/403 仍失败关闭）；仅 `publish` 持有 `contents: read + packages: write`，并在任何 registry 写入前复查同名标签缺席。静态门禁已断言各 job 权限边界。
- **本地实测**（macOS arm64 / Docker Desktop 29.2.0，仅本地改动，无远程写入）：
  - `cargo test --offline --locked --manifest-path faucet/Cargo.toml`：60/60 通过；`--features local-mock`：70/70 通过。
  - `bash faucet/scripts/test-release-gate.sh`：**53/53** 通过（新增 checkout 本地标签改写复现、隔离远端附注标签成功路径、轻量远端标签、blob 目标附注标签、标签提交与 HEAD/事件 SHA 不一致、HEAD 匹配标签但事件 SHA 不匹配、Cargo 版本不匹配、旧版 `v0.1.0` 拒绝及 fetch/清凭据顺序静态断言）。
  - `bash faucet/scripts/publish-ghcr.sh --version v0.1.1`：干净工作区下真实构建本地候选镜像，OCI 标签、`--help` real-only、裸启动/缺密钥拒启（退出码均为 1）及 loopback `pudge_stub` 实模式启动冒烟全部通过，本地 `:latest` 未改动。
- **Sentinel 独立只读复核收敛**：Sentinel（Pi `kimi-coding/kimi-for-coding`）审查 `e74de8d` 给出 **Pass（0 阻断项）**；其 3 项非阻断建议（§7 历史命令与计数易误导、证据检查名残留 `latest_not_moved_to_v0_1_0`、事件 SHA 不匹配用例构造状态与描述不完全吻合）已全部修复并复测通过。Sentinel 会话未暴露命令执行工具，测试由主会话实际运行并交叉核对。
- **未验证项**：GitHub Actions 云端 `faucet-release.yml` 全流程（含私有 GHCR `push-by-digest`、QEMU arm64 冒烟、`imagetools create` 提升）需待经理验收后创建唯一发布执行单推送 `v0.1.1` 附注标签时产生。
