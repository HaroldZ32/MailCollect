# MailCollect 主题清单 v1

主题为 UTF-8 JSON 声明，经本机 HTTP 服务校验和保存，由 iced 映射到语义 token。AC-M3-05 的正式入口为设置页的导入、预览/切换与恢复默认。主题数据不会改变邮件 HTML 净化、远程内容策略、账号颜色映射或平台打印行为。[M3 HTTP 总则](M3_API.md)

## 1. 清单和取值

文档不超过 32 KiB，JSON 深度不超过 8。未知字段、重复键、非法 UTF-8、空名称或不支持的版本返回 400 `invalid_input`。`id` 使用 1–64 字节的小写 ASCII `[a-z][a-z0-9.-]*`。`default` 保留给内建主题。`name` trim 后须非空，最多 80 个 Unicode 字符且无控制字符。`tokens` 必填，至少包含一个有效覆盖值。子组和每个 token 均可省略，缺省直接取内建主题的值。

```ts
type HexColor = string;
type FontFamily = "notoSansCjkSc" | "systemSans" | "systemMono";
type ColorToken = "bgTop" | "bgBottom" | "surface" | "surfaceHover" | "surfaceSunken"
  | "divider" | "text" | "textMuted" | "textFaint" | "textInverse"
  | "accent" | "accentStrong" | "accentSoft" | "accentLine"
  | "success" | "warning" | "danger" | "dangerSoft" | "today" | "iris";
interface ThemeManifestV1 {
  schemaVersion: 1;
  id: string;
  name: string;
  tokens: {
    colors?: Partial<Record<ColorToken, HexColor>>;
    fonts?: {ui?: FontFamily; mono?: FontFamily; baseSize?: number};
    radii?: {card?: number; control?: number; tag?: number};
  };
}
```

颜色只接受 ASCII `#RRGGBB` 或 `#RRGGBBAA`，大小写十六进制均可，`AA` 为最后的 alpha 通道。对比和语义功能以现有对应 token 应用。`baseSize` 为 11–22 的整数，单位为逻辑像素。圆角为 0–32 的整数逻辑像素。字体值是应用内映射的枚举，跨平台找不到系统字形时仍使用随应用分发的 Noto Sans CJK SC 回退。清单无字体文件、路径、URL、CSS、脚本、着色器和插值表达式，主题不产生网络或额外文件读写。阴影、间距和版面继续由宿主布局确定。

一个有效的主题覆盖如下。

```json
{
  "schemaVersion": 1,
  "id": "paper-blue",
  "name": "浅蓝纸面",
  "tokens": {
    "colors": {"surface": "#F7FBFFF0", "accent": "#265CA8"},
    "fonts": {"ui": "notoSansCjkSc", "baseSize": 14},
    "radii": {"card": 16}
  }
}
```

## 2. HTTP 与存储

`ThemeSummary` 为 `{id:string,name:string,builtIn:boolean}`。`ThemeView` 为 `{manifest:ThemeManifestV1,builtIn:boolean}`。内建 `default` 读回的是 schema v1 清单及其实际 token；其目录行始终存在。

| 请求 | 成功响应 |
| --- | --- |
| `GET /api/themes` | 200 `{items:ThemeSummary[],activeId:string}`。内建默认在先，其余按 ID 排序。 |
| `GET /api/themes/:id` | 200 `{theme:ThemeView}`，包含可预览的完整清单。未知 ID 返回 404。 |
| `POST /api/themes` | JSON `ThemeManifestV1` → 201 `{theme:ThemeView}`。导入后可预览，需另行激活。重复 ID 返回 409，无隐式覆盖。 |
| `PUT /api/themes/active {themeId:string}` | 200 `{activeId:string}`。只接受已知主题，`default` 恢复内建并将已配置 ID 写为 `default`。未知 ID 返回 404 且不写入。重复激活已配置的相同 ID 无变化。 |
| `DELETE /api/themes/:id` | 200 `{ok:true,activeId:string}`。删除当前自定义主题与恢复默认同事务；删除 `default` 返回 409，未知 ID 返回 404。 |

已校验的自定义清单与选项由服务端持久化，切换同事务更新既有 `/api/settings` 的 `themeId`。旧 `PUT /api/settings` 仍接受任何按 M1/M2 合法的 `themeId` 字符串，包括未知 ID，返回 200 并原样保存和回显，后续 `GET /api/settings` 回同值。未知 ID 的渲染与 `GET /api/themes` 的有效 `activeId` 使用内建 `default`；读取或渲染回退不覆盖配置字符串。显式 `PUT /api/themes/active` 仍校验主题是否存在，未知 ID 返回 404。

安装、删除或有效选择实际改变后发 `themes-changed {activeId:string}`；客户端重读目录及激活清单，重连或缓存丢失时重读。旧设置从一个未知 ID 改为另一个未知 ID，或从 `default` 改为未知 ID 时，设置允许按原合同写入并记账，有效主题未变，不发该事件。显式恢复默认同样按有效主题是否变化决定选择失效通知。实际设置或清单无变化时不追加日志。主题清单版本与 SQLite schema 版本独立。独立覆盖未知 ID 的旧写入/回读、有效默认回退、无有效变化时无主题事件，以及显式激活同一未知 ID 时 404、不修改已保存值。[事件与持久化](M3_API.md#6-事件与持久化)

## 3. 桌面接线和验收

设置页从本地文件选择器读取清单字节，通过 HTTP 导入。预览使用解析后的主题 token，只有用户确认切换后写入选择。Shell、阅读、撰写、列表和通用控件使用同一个已解析 token 集，切换无需重启且不能只修改下拉框。还原默认继续保留自定义清单。损坏清单、未知版本、非法值、不受支持字段和重复 ID 显示类型化错误且不影响当前主题。独立验收在真实 iced 窗口比较内建、导入、激活、重启读回和还原场景，覆盖中文回退，HTTP 验证稳定 ID、错误信封和无变化写入。所有测试只使用本地合成清单。
