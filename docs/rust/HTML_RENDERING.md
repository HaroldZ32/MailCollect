# M1 邮件正文渲染

T79 的阅读器使用 iced 原生文本控件显示 HTML 安全视图和纯文本。冻结需求允许在引擎未达到安全或保真度要求时使用这一降级路径。M1 可显示段落、换行、列表、表格单元格的文本和折叠引文。复杂表格、CSS 样式、行内图片与链接交互不在此实现的保真度范围内。

## iced_webview_v2 和 litehtml 探查

查阅了 0.1.8 的发布清单及同标签的示例与更新循环。该版本支持 iced 0.14，示例用 `PageType::Html` 打开包含嵌套表格和 CSS 的邮件，并以 16 毫秒的更新订阅驱动渲染。`litehtml` 不执行 JavaScript，但 `WebView` 配置 `on_action` 后，更新循环会收集待加载图片、解析 URL 并调用 `fetch_image`。走 URL 页面时，库还会获取样式表和 CSS `@import`。使用原样集成会给客户端增加资源加载路径，而冻结 API §5.3 允许净化后的 HTML 保留图片 URL。 [发布清单](https://docs.rs/crate/iced_webview_v2/0.1.8/source/Cargo.toml) · [邮件示例](https://github.com/franzos/iced_webview_v2/blob/v0.1.8/examples/email.rs) · [更新循环](https://github.com/franzos/iced_webview_v2/blob/v0.1.8/src/webview/advanced.rs) · [资源获取](https://github.com/franzos/iced_webview_v2/blob/v0.1.8/src/fetch.rs)

- `cargo info --offline iced_webview_v2@0.1.8` 退出 101。此版本未缓存。
- `CARGO_NET_RETRY=0 CARGO_HTTP_TIMEOUT=12 cargo info iced_webview_v2@0.1.8` 退出 101。网络返回了包，但文件沙箱禁止写入 Cargo registry 缓存，Cargo 无法保存依赖。
- `dpkg-query` 显示本机未安装用于图形后端的 Cairo、GdkPixbuf 与 Pango 开发包。本轮没有运行 litehtml 的像素或保真度验收。降级决策基于发布代码中的加载路径与本机依赖阻塞。

## 安全边界与验收

服务端执行 HTML 白名单净化。客户端在 `BodyText::html` 投影中只读取可显示文本及换行、列表和引文分隔等结构。属性及脚本、样式、内嵌帧等容器不参与显示。实体解码后的内容直接交给 iced 文本控件。例如 `&lt;img&gt;` 显示为字面文本。正文渲染路径没有 URL 加载器、HTML 执行器或浏览器导航。HTML 安全视图显示「远程内容已阻止」。M1 的放行策略见 [API 契约 §1.6 和 §5.3](API_CONTRACT.md#16-安全不变量全端点适用)。

附件仅在用户确认本地绝对目标路径后，经带鉴权的 `GET /api/messages/:id/attachments/:attachmentId` 请求获取。客户端按原始字节独占新建文件，目标已经存在时返回错误。邮件中提供的附件名只用于显示。附件保存在用户输入的路径，不会自动打开、预览或执行。

`cargo test -p mc-app --locked --offline -- --test-threads=2` 覆盖了含远程图片、`script`、`iframe`、`style`、`svg`、事件属性和 `javascript:` 链接的合成 HTML，验证投影输出只保留文本及引文。另一个用例通过回环 HTTP 验证附件鉴权、字节保持与覆盖拒绝。完整桌面入口的滚动、点击和 Xvfb 视觉证据在集成工作中验证。
