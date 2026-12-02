//! Version-one declarative theme manifests and HTTP representations.

use serde::{Deserialize, Deserializer, Serialize};

pub const MAX_MANIFEST_BYTES: usize = 32 * 1024;
pub const DEFAULT_ID: &str = "default";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FontFamily {
    NotoSansCjkSc,
    SystemSans,
    SystemMono,
}

// Optional overrides accept omission. An explicit null has no token value.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(de: D) -> Result<Option<T>, D::Error> {
    T::deserialize(de).map(Some)
}

macro_rules! overrides {
    ($name:ident { $($field:ident: $kind:ty),+ $(,)? }) => {
        #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        pub struct $name {
            $(#[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
            pub $field: Option<$kind>,)+
        }
    }
}

overrides!(Colors {
    bg_top: HexColor,
    bg_bottom: HexColor,
    surface: HexColor,
    surface_hover: HexColor,
    surface_sunken: HexColor,
    divider: HexColor,
    text: HexColor,
    text_muted: HexColor,
    text_faint: HexColor,
    text_inverse: HexColor,
    accent: HexColor,
    accent_strong: HexColor,
    accent_soft: HexColor,
    accent_line: HexColor,
    success: HexColor,
    warning: HexColor,
    danger: HexColor,
    danger_soft: HexColor,
    today: HexColor,
    iris: HexColor,
});
overrides!(Fonts {
    ui: FontFamily,
    mono: FontFamily,
    base_size: u8
});
overrides!(Radii {
    card: u8,
    control: u8,
    tag: u8
});
overrides!(Tokens {
    colors: Colors,
    fonts: Fonts,
    radii: Radii
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct HexColor([u8; 4]);

impl HexColor {
    pub const fn rgb(red: u8, green: u8, blue: u8) -> Self {
        Self([red, green, blue, 255])
    }
    pub const fn rgba(red: u8, green: u8, blue: u8, alpha: u8) -> Self {
        Self([red, green, blue, alpha])
    }
    pub const fn channels(self) -> [u8; 4] {
        self.0
    }
}

impl TryFrom<String> for HexColor {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        let bad = "颜色必须为 #RRGGBB 或 #RRGGBBAA";
        let digits = value.strip_prefix('#').ok_or(bad)?;
        if !matches!(digits.len(), 6 | 8) || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(bad);
        }
        let mut output = [255; 4];
        for (index, component) in output.iter_mut().take(digits.len() / 2).enumerate() {
            *component =
                u8::from_str_radix(&digits[index * 2..index * 2 + 2], 16).map_err(|_| bad)?;
        }
        Ok(Self(output))
    }
}

impl From<HexColor> for String {
    fn from(value: HexColor) -> Self {
        let [r, g, b, a] = value.0;
        if a == 255 {
            format!("#{r:02X}{g:02X}{b:02X}")
        } else {
            format!("#{r:02X}{g:02X}{b:02X}{a:02X}")
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ThemeManifest {
    pub schema_version: u8,
    pub id: String,
    pub name: String,
    pub tokens: Tokens,
}

fn check_depth(bytes: &[u8]) -> Result<(), &'static str> {
    let mut depth = 0_u8;
    let mut quoted = false;
    let mut escape = false;
    for &byte in bytes {
        if quoted {
            if escape {
                escape = false;
            } else if byte == b'\\' {
                escape = true;
            } else if byte == b'"' {
                quoted = false;
            }
        } else {
            match byte {
                b'"' => quoted = true,
                b'{' | b'[' => {
                    depth += 1;
                    if depth > 8 {
                        return Err("主题清单 JSON 深度超过 8");
                    }
                }
                b'}' | b']' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    Ok(())
}

impl ThemeManifest {
    pub fn parse_import(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err("主题清单超过 32 KiB");
        }
        check_depth(bytes)?;
        let mut manifest: Self =
            serde_json::from_slice(bytes).map_err(|_| "主题清单 JSON 或 token 无效")?;
        manifest.validate_import()?;
        manifest.name = manifest.name.trim().to_owned();
        Ok(manifest)
    }

    pub fn validate_import(&self) -> Result<(), &'static str> {
        if self.schema_version != 1 {
            return Err("不支持该主题版本");
        }
        let mut id = self.id.bytes();
        if self.id == DEFAULT_ID
            || self.id.len() > 64
            || !id.next().is_some_and(|byte| byte.is_ascii_lowercase())
            || !id.all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-')
            })
        {
            return Err("主题 ID 无效或为保留值");
        }
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > 80 || self.name.chars().any(char::is_control) {
            return Err("主题名称无效");
        }
        let colors = self
            .tokens
            .colors
            .as_ref()
            .is_some_and(|group| *group != Colors::default());
        let fonts = self
            .tokens
            .fonts
            .as_ref()
            .is_some_and(|group| *group != Fonts::default());
        let radii = self
            .tokens
            .radii
            .as_ref()
            .is_some_and(|group| *group != Radii::default());
        if !(colors || fonts || radii) {
            return Err("至少需要一个主题覆盖值");
        }
        if self
            .tokens
            .fonts
            .as_ref()
            .and_then(|group| group.base_size)
            .is_some_and(|size| !(11..=22).contains(&size))
        {
            return Err("字体大小须在 11 至 22 之间");
        }
        if let Some(group) = &self.tokens.radii
            && [group.card, group.control, group.tag]
                .into_iter()
                .flatten()
                .any(|radius| radius > 32)
        {
            return Err("圆角须在 0 至 32 之间");
        }
        Ok(())
    }

    pub fn builtin() -> Self {
        let rgb = |value: u32| HexColor::rgb((value >> 16) as u8, (value >> 8) as u8, value as u8);
        let rgba = |value: u32, alpha| {
            let [r, g, b, _] = rgb(value).channels();
            HexColor::rgba(r, g, b, alpha)
        };
        Self {
            schema_version: 1,
            id: DEFAULT_ID.into(),
            name: "内建默认".into(),
            tokens: Tokens {
                colors: Some(Colors {
                    bg_top: Some(rgb(0xEEF5FD)),
                    bg_bottom: Some(rgb(0xDBEAFE)),
                    surface: Some(rgba(0xFFFFFF, 199)),
                    surface_hover: Some(rgba(0xFFFFFF, 219)),
                    surface_sunken: Some(rgba(0xE2EFFD, 140)),
                    divider: Some(rgba(0x2F7CF6, 46)),
                    text: Some(rgb(0x0F2540)),
                    text_muted: Some(rgb(0x5B7290)),
                    text_faint: Some(rgb(0x8CA2B9)),
                    text_inverse: Some(rgb(0xF7FBFF)),
                    accent: Some(rgb(0x2F7CF6)),
                    accent_strong: Some(rgb(0x1E67DC)),
                    accent_soft: Some(rgba(0x2F7CF6, 31)),
                    accent_line: Some(rgba(0x2F7CF6, 46)),
                    success: Some(rgb(0x1E9E71)),
                    warning: Some(rgb(0xC9803A)),
                    danger: Some(rgb(0xD45B63)),
                    danger_soft: Some(rgba(0xD45B63, 31)),
                    today: Some(rgb(0xE4705F)),
                    iris: Some(rgb(0x6C7CF5)),
                }),
                fonts: Some(Fonts {
                    ui: Some(FontFamily::NotoSansCjkSc),
                    mono: Some(FontFamily::SystemMono),
                    base_size: Some(14),
                }),
                radii: Some(Radii {
                    card: Some(20),
                    control: Some(14),
                    tag: Some(10),
                }),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThemeSummary {
    pub id: String,
    pub name: String,
    pub built_in: bool,
}

impl std::fmt::Display for ThemeSummary {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThemeView {
    pub manifest: ThemeManifest,
    pub built_in: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThemesResponse {
    pub items: Vec<ThemeSummary>,
    pub active_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemeResponse {
    pub theme: ThemeView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ActivateTheme {
    pub theme_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveTheme {
    pub active_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteTheme {
    pub ok: bool,
    pub active_id: String,
}
