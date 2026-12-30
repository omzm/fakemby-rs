# fakemby-rs

FAKEMBY 的 Rust 重写：MacCMS 源站转 Emby 服务，带管理面板、本地 SQLite 同步、TMDB 匹配与画质探测。

Node 版在 `omzm/FAKEMBY`（当前线上 1.0.25）。Rust 版与 Node 版共用同一个 SQLite 库文件（`czzy.db`，同一 schema），可直接接管线上库，不需要导库。

## 状态：移植中

已移植（带测试，`cargo test` 全过）：

| 模块 | 内容 |
| --- | --- |
| `matcher::normalize` | 标题归一化、去画质后缀、季标记剥离、剧名、尾部年份 |
| `matcher::season` | 季号解析（中文数字、特别集默认第 0 季、N之、续篇） |
| `matcher::score` | 标题打分（子串分支、二元组 Jaccard、特别节目惩罚） |
| `matcher::queries` | TMDB 搜索查询生成（别名桥、sub 桥） |
| `quality::sps` | H.264 SPS 解析真实分辨率 |
| `quality::width` | 等效宽度、屏蔽阈值 |
| `db` / `db::schema` | SQLite 连接、建表、列迁移、FTS5 trigram、meta 读写 |
| `config` | 环境变量与常量（与 Node 版同名同默认值） |
| `http` | 路由（先行 `GET /panel/api/version`） |

面板前端（`panel/`）沿用 Node 版原样，不重写。详细进度见 `ROADMAP.md`。

## 构建与运行

```bash
cargo test            # 单元测试
cargo run --release   # 启动，默认 0.0.0.0:8096
```

环境变量与 Node 版一致：`PORT`、`HOST`、`DATA_DIR`、`PANEL_PASSWORD`、`TOKEN_SECRET`、`SERVER_NAME`、`SYNC_INTERVAL_MIN`、`PLAY_CACHE_MIN`、`DETAIL_CACHE_MIN`。

## 规约

已移植模块的测试用例以 Node 版单测为规约：先用 Node 原函数跑出期望值（oracle），再写成 Rust 测试。JS 与 Rust 正则的差异已逐一对齐（见各模块头的注释），如：

- JS `\d` 只认 ASCII 数字，Rust `\d` 认 Unicode 数字——代码里一律写 `[0-9]`。
- Rust `regex` 不支持前瞻 `(?!分)`，`base_title` 里用手写扫描实现。
- FTS5 trigram 只能查 ≥3 字的词，Node 版同款守卫，短词回退 LIKE。
