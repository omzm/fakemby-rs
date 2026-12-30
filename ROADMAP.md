# 移植路线（Node → Rust）

Node 版：`omzm/FAKEMBY`（`src/server/00-14`，当前线上 1.0.25）。
Rust 版与 Node 版共用同一 SQLite 库与同一面板前端，只换服务端语言。

## 已完成

- [x] 脚手架：Cargo 工程、模块拆分、工具链（rustc 1.101）
- [x] `config`（00）、`db` + `db::schema`（01，含 FTS5 与列迁移）
- [x] `matcher` 纯函数（05 的一半）：`normalize` / `season` / `score` / `queries`
- [x] `quality::sps` / `quality::width`（11 的纯函数部分）
- [x] `http` 先行：`GET /panel/api/version`
- [x] 面板前端原样复用（`panel/`）

## 待移植（按依赖顺序）

- [x] `source`：MacCMS `videolist` 抓取、`episodesOf` / `isMovie` / `shareToPlay`
- [x] `tmdb`：`tmdbGet`（Bearer / `api_key`）、key 的 AES-256-GCM 存储、季年份缓存（404 → `None` 三态）
- [x] `matcher` 剩余：自动匹配编排（季存在性检查、剧集跨度兜底、别名表、缩短查询、按季分条目）
- [x] `sync`：全量/增量、断点续跑、每日统计、`detail_cache` 1 天清理
- [x] `query`：列表查询、画质过滤谓词、FTS/LIKE 搜索
- [x] `emby`：`/Shows` / `/Seasons` / `/Episodes` / `/Items`、季聚合、综艺集号日期映射
- [x] `playback`：播放源解析、详情缓存、源站抖动退回旧缓存
- [x] `quality` 剩余：分片抓取、后台探测循环、屏蔽统计、手动放出来
- [x] `panel`：登录、状态、今日入库、匹配、画质开关、详情接口
- [x] `http` 剩余：Emby 路由、面板静态资源、gzip、cookie 鉴权
- [x] `updater`：检查更新、换二进制后重启
- [x] 匹配器循环改单步：`step_full` / `step_incremental` / `step_retry_failed`，
      后台任务逐行放锁，面板/Emby 不被全量扫描卡住（Node 版是整轮占住循环）
- [x] `Db` 共享包装（`Arc<Mutex<Connection>>`）：HTTP 处理与后台任务共用，
      每次只在同步的数据库操作期间持有，绝不跨 `await`

## 上线前必做

- [x] 对线上 `czzy.db` 快照跑全量回归：匹配数、画质统计、今日入库与 Node 版一致
      （2026-12-31 04:20 快照验证通过：items 88,226、已匹配 76,944、已探 88,207、
      已屏蔽 34,683，四项与 Node 线上完全一致；「今日入库」Rust 35 vs Node 4
      是时区口径差：回归机是 UTC，Node 服务器是 CST，SQL 按各自时区核对均一致）
- [ ] 与 Rex 实测：季聚合、特别季、起播
- [ ] 切换方案：停 Node 服务 → 起 Rust 二进制（同端口 8096、同数据目录）→ 验证 → 回滚只需换回 Node 服务
      （2026-12-31 用户选了先在 1 号机并行跑着测，不切域名，切换暂缓）

## 部署（1 号机并行实例）

- 2026-12-31 04:37 已在 1 号机（188.239.20.105，Ubuntu 20.04）并行跑起：
  `/opt/fakemby-rs/`，systemd 服务 `fakemby-rs.service`（见仓库内同名文件），
  端口 8096，库为 04:19 快照的拷贝，`.env` 从 2 号机生产环境复制
  （DATA_DIR/PORT/HOST/TRUST_PROXY 已按 1 号机改过），`ufw allow 8096/tcp` 已开。
  访问：`http://188.239.20.105:8096`，面板密码与 2 号机相同。
  实测内存约 27MB（Node 版约 241MB），启动同步增量 0 增 1 改。
- 必须是 musl 静态版：本机编的 glibc 版要 glibc 2.39 + libssl.so.3，
  1 号机是 glibc 2.31 + OpenSSL 1.1，起不来（exit 127）。
  构建：`rustup target add x86_64-unknown-linux-musl`，
  `cargo build --release --target x86_64-unknown-linux-musl`，
  产物 `target/x86_64-unknown-linux-musl/release/fakemby`（13.8MB，`ldd` 报 statically linked）。
  另须 `reqwest` 关默认 TLS：`default-features = false`，只留 `rustls-tls`，
  否则默认的 native-tls 还会链 libssl.so.3。
