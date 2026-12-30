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

- [ ] `source`：MacCMS `videolist` 抓取、`episodesOf` / `isMovie` / `shareToPlay`
- [ ] `tmdb`：`tmdbGet`（Bearer / `api_key`）、key 的 AES-256-GCM 存储、季年份缓存（404 → `None` 三态）
- [x] `matcher` 剩余：自动匹配编排（季存在性检查、剧集跨度兜底、别名表、缩短查询、按季分条目）
- [x] `sync`：全量/增量、断点续跑、每日统计、`detail_cache` 1 天清理
- [ ] `query`：列表查询、画质过滤谓词、FTS/LIKE 搜索
- [ ] `emby`：`/Shows` / `/Seasons` / `/Episodes` / `/Items`、季聚合、综艺集号日期映射
- [ ] `playback`：播放源解析、详情缓存、源站抖动退回旧缓存
- [ ] `quality` 剩余：分片抓取、后台探测循环、屏蔽统计、手动放出来
- [ ] `panel`：登录、状态、今日入库、匹配、画质开关、详情接口
- [ ] `http` 剩余：Emby 路由、面板静态资源、gzip、cookie 鉴权
- [ ] `updater`：检查更新、换二进制后重启

## 上线前必做

- [ ] 对线上 `czzy.db` 快照跑全量回归：匹配数、画质统计、今日入库与 Node 版一致
- [ ] 与 Rex 实测：季聚合、特别季、起播
- [ ] 切换方案：停 Node 服务 → 起 Rust 二进制（同端口 8096、同数据目录）→ 验证 → 回滚只需换回 Node 服务
