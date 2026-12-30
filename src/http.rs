//! 路由与 HTTP 服务：对标 Node 版 `10-http.js` 与 `14-router.js`。
//!
//! 先行：`GET /panel/api/version`。后续切片接线：Emby 路由、面板 API、
//! 面板静态资源（`panel/`）、gzip、面板 cookie 鉴权。

use axum::{Json, Router};
use serde_json::{json, Value};

pub fn router(version: String) -> Router {
    Router::new().route(
        "/panel/api/version",
        axum::routing::get(
            move || async move { Json(json!({ "version": version })) as Json<Value> },
        ),
    )
}
