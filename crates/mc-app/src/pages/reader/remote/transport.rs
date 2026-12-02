use std::io::Cursor;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use image::{ImageFormat, ImageReader, Limits};
use mc_shared::remote_content::{Policy, Resource, http_url};
use reqwest::{StatusCode, Url, header};

use crate::net::ApiClient;

const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_DIMENSION: u32 = 2048;

#[derive(Debug, Clone, Copy, thiserror::Error)]
pub enum ImageError {
    #[error("图片目标未通过验证")]
    Destination,
    #[error("远程图片授权已变化")]
    Revision,
    #[error("无法读取远程图片")]
    Transport,
    #[error("图片格式或尺寸不受支持")]
    Contents,
}

pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub async fn download(
    client: &ApiClient,
    revision: &str,
    resource: &Resource,
) -> Result<Pixels, ImageError> {
    let transport = Http {
        api: client,
        revision,
    };
    let data = fetch(&transport, resource).await?;
    let pixels = tokio::task::spawn_blocking(move || decode(data))
        .await
        .map_err(|_| ImageError::Contents)??;
    transport.confirm().await?;
    Ok(pixels)
}

struct Encoded {
    format: ImageFormat,
    bytes: Vec<u8>,
}

enum Reply {
    Redirect(String),
    Image(Encoded),
}

trait Transport {
    async fn confirm(&self) -> Result<(), ImageError>;
    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, ImageError>;
    async fn get(&self, url: Url, addresses: &[SocketAddr]) -> Result<Reply, ImageError>;
}

async fn fetch(transport: &impl Transport, resource: &Resource) -> Result<Encoded, ImageError> {
    let mut url = http_url(&resource.url).ok_or(ImageError::Destination)?;
    for _ in 0..=3 {
        if url.origin().ascii_serialization() != resource.origin {
            return Err(ImageError::Destination);
        }
        transport.confirm().await?;
        let host = url.host_str().ok_or(ImageError::Destination)?;
        let port = url.port_or_known_default().ok_or(ImageError::Destination)?;
        let addresses = transport
            .resolve(host.trim_matches(['[', ']']), port)
            .await?;
        if addresses.is_empty()
            || addresses
                .iter()
                .any(|address| !public(address.ip()) || address.port() != port)
        {
            return Err(ImageError::Destination);
        }
        transport.confirm().await?;
        match transport.get(url.clone(), &addresses).await? {
            Reply::Image(data) => return Ok(data),
            Reply::Redirect(location) => {
                if location.contains(['\\', '\t', '\r', '\n']) {
                    return Err(ImageError::Destination);
                }
                if let Some(authority) = location
                    .strip_prefix("//")
                    .or_else(|| location.split_once("://").map(|(_, tail)| tail))
                    && authority
                        .split(['/', '?', '#'])
                        .next()
                        .is_some_and(|part| part.contains('@'))
                {
                    return Err(ImageError::Destination);
                }
                let target = url.join(&location).map_err(|_| ImageError::Destination)?;
                // Account/site permission carries only to the original origin.
                url = http_url(target.as_str()).ok_or(ImageError::Destination)?;
            }
        }
    }
    Err(ImageError::Destination)
}

fn public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 168, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => {
            let [first, second, ..] = ip.segments();
            (0x2000..=0x3fff).contains(&first)
                && !matches!(
                    (first, second),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002 | 0x3fff, _)
                )
        }
    }
}

struct Http<'a> {
    api: &'a ApiClient,
    revision: &'a str,
}

impl Transport for Http<'_> {
    async fn confirm(&self) -> Result<(), ImageError> {
        let current: Policy = self
            .api
            .get_json("/api/settings/remote-content")
            .await
            .map_err(|_| ImageError::Revision)?;
        if current.revision == self.revision {
            Ok(())
        } else {
            Err(ImageError::Revision)
        }
    }

    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, ImageError> {
        let lookup = tokio::net::lookup_host((host, port));
        let addresses = tokio::time::timeout(Duration::from_secs(4), lookup)
            .await
            .map_err(|_| ImageError::Destination)?
            .map_err(|_| ImageError::Destination)?;
        Ok(addresses.collect())
    }

    async fn get(&self, url: Url, addresses: &[SocketAddr]) -> Result<Reply, ImageError> {
        let host = url.host_str().ok_or(ImageError::Destination)?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(host, addresses)
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| ImageError::Transport)?;
        let mut response = client
            .get(url)
            .header(header::ACCEPT, "image/png, image/jpeg")
            .send()
            .await
            .map_err(|_| ImageError::Transport)?;
        if !response
            .remote_addr()
            .is_some_and(|peer| addresses.contains(&peer))
        {
            return Err(ImageError::Destination);
        }
        if matches!(
            response.status(),
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or(ImageError::Destination)?;
            return Ok(Reply::Redirect(location.to_owned()));
        }
        if !response.status().is_success() {
            return Err(ImageError::Transport);
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_BYTES as u64)
        {
            return Err(ImageError::Contents);
        }
        let format = match response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
        {
            Some("image/png") => ImageFormat::Png,
            Some("image/jpeg") => ImageFormat::Jpeg,
            _ => return Err(ImageError::Contents),
        };
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| ImageError::Transport)? {
            if chunk.len() > MAX_BYTES - bytes.len() {
                return Err(ImageError::Contents);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(Reply::Image(Encoded { format, bytes }))
    }
}

fn decode(data: Encoded) -> Result<Pixels, ImageError> {
    let mut reader = ImageReader::with_format(Cursor::new(data.bytes), data.format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(|_| ImageError::Contents)?
        .into_rgba8();
    let (width, height) = image.dimensions();
    Ok(Pixels {
        width,
        height,
        rgba: image.into_raw(),
    })
}

#[cfg(test)]
mod tests;
