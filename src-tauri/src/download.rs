//! 仅导出所选分 P 的公开音轨。URL 由 Rust 解析，文件只能写到系统下载目录。
use crate::proxy;
use reqwest::{header, Response, StatusCode};
use std::io::{ErrorKind, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::{NamedTempFile, TempPath};
use tokio::fs::File;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

const WRITE_ERROR: &str = "无法保存音频，请检查下载文件夹权限和磁盘空间";

fn file_stem(title: &str) -> String {
    let mut name = String::new();
    for ch in title.chars() {
        if name.len() + ch.len_utf8() > 180 {
            break; // 为扩展名和重名序号留空间，不截断 UTF-8
        }
        if ch.is_control() || r#"<>:"/\|?*"#.contains(ch) {
            name.push('_');
        } else {
            name.push(ch);
        }
    }
    let name = name.trim_matches(|c: char| c.is_whitespace() || c == '.');
    if name.is_empty() {
        return "音频".into();
    }
    // Windows 设备名即便带扩展名仍保留。
    let reserved = regex::Regex::new(r"(?i)^(con|prn|aux|nul|(com|lpt)[0-9¹²³])\s*(\.|$)").unwrap();
    if reserved.is_match(name) {
        return format!("_{name}");
    }
    name.to_owned()
}

// 在落盘时原子地排除重名，避免同时下载同名分 P 时互相覆盖。
fn publish(mut temp: TempPath, dir: &Path, title: &str) -> Result<PathBuf, String> {
    let stem = file_stem(title);
    for n in 0..1000 {
        let path = if n == 0 {
            dir.join(format!("{stem}.m4a"))
        } else {
            dir.join(format!("{stem} ({n}).m4a"))
        };
        match temp.persist_noclobber(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.error.kind() == ErrorKind::AlreadyExists => temp = e.path,
            Err(_) => return Err(WRITE_ERROR.into()),
        }
    }
    Err("同名文件过多，请先整理下载文件夹".into())
}

/// 返回本次响应的结束位置（不含）和文件总长。忽略 Range 的节点只可从头完整下载。
fn response_bounds(res: &Response, start: u64, requested_end: u64) -> Option<(u64, u64)> {
    match res.status() {
        StatusCode::OK if start == 0 && !res.headers().contains_key(header::CONTENT_RANGE) => {
            let size = res.content_length()?;
            (size >= 8).then_some((size, size))
        }
        StatusCode::PARTIAL_CONTENT => {
            let value = res.headers().get(header::CONTENT_RANGE)?.to_str().ok()?;
            let (range, size) = value.strip_prefix("bytes ")?.split_once('/')?;
            let (from, to) = range.split_once('-')?;
            let size = size.parse::<u64>().ok()?;
            let to = to.parse::<u64>().ok()?;
            if from.parse::<u64>().ok()? != start || to < start || to > requested_end || to >= size
            {
                return None;
            }
            let next = to + 1;
            if next < 8 || res.content_length().is_some_and(|len| len != next - start) {
                return None;
            }
            Some((next, size))
        }
        _ => None,
    }
}

async fn transfer(
    file: &mut File,
    urls: Vec<String>,
    mut progress: impl FnMut(u8),
) -> Result<(), String> {
    let client = proxy::media_client()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| "无法连接音频服务器")?;
    let mut offset = 0u64;
    let mut total = None;
    let mut reported = 0;
    // 失败时从最后一个已校验分块的末尾切换节点，绝不拼接不完整的分块。
    'source: for url in urls {
        file.set_len(offset).await.map_err(|_| WRITE_ERROR)?;
        file.seek(SeekFrom::Start(offset))
            .await
            .map_err(|_| WRITE_ERROR)?;
        loop {
            let end = offset.saturating_add(proxy::CHUNK - 1);
            let Ok(mut res) = proxy::media_request(&client, &url)
                .header(header::RANGE, format!("bytes={offset}-{end}"))
                .send()
                .await
            else {
                continue 'source;
            };
            let Some((next, size)) = response_bounds(&res, offset, end) else {
                continue 'source;
            };
            if total.is_some_and(|prev| size != prev) {
                continue 'source;
            }
            let mut pos = offset;
            let mut prefix = [0; 8];
            loop {
                let chunk = match res.chunk().await {
                    Ok(Some(chunk)) if chunk.len() as u64 <= next - pos => chunk,
                    Ok(None) if pos == next => break,
                    _ => continue 'source,
                };
                // 拒绝 CDN 返回的 HTML 错误页等，允许 ftyp 文件头跨网络包。
                if pos < 8 {
                    let from = pos as usize;
                    let len = chunk.len().min(8 - from);
                    prefix[from..from + len].copy_from_slice(&chunk[..len]);
                    if from + len == 8 && &prefix[4..] != b"ftyp" {
                        continue 'source;
                    }
                }
                file.write_all(&chunk).await.map_err(|_| WRITE_ERROR)?;
                pos += chunk.len() as u64;
                let percent = (pos.saturating_mul(100) / size).min(99) as u8;
                if percent > reported {
                    progress(percent);
                    reported = percent;
                }
            }
            if next == size {
                return Ok(());
            }
            offset = next;
            total = Some(size);
        }
    }
    // reqwest 错误可能带完整签名 URL，不返回给前端。
    Err("无法获取完整音频，请检查网络后重试".into())
}

pub(crate) async fn save_audio(
    dir: &Path,
    title: &str,
    mut urls: Vec<String>,
    mut progress: impl FnMut(u8),
) -> Result<PathBuf, String> {
    proxy::prioritize(&mut urls);
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|_| WRITE_ERROR)?;
    let (file, temp) = NamedTempFile::new_in(dir)
        .map_err(|_| WRITE_ERROR)?
        .into_parts();
    let mut file = File::from_std(file);
    transfer(&mut file, urls, &mut progress).await?;
    file.flush().await.map_err(|_| WRITE_ERROR)?;
    drop(file);
    let path = publish(temp, dir, title)?;
    progress(100);
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::HeaderMap, routing::get, Router};
    use std::fs;

    #[test]
    fn titles_stay_inside_download_dir() {
        assert_eq!(file_stem(" ../现场:第二首?\\demo. "), "_现场_第二首__demo");
        assert_eq!(file_stem(" ... "), "音频");
        assert_eq!(file_stem("cOn.demo"), "_cOn.demo");
        assert_eq!(file_stem("LPT1"), "_LPT1");
        assert_eq!(file_stem(&"歌".repeat(100)), "歌".repeat(60));
    }

    // 本地 HTTP 模拟两个 CDN 节点。测试运行时不访问 B 站或用户的下载目录。
    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn resumes_at_confirmed_range_without_overwriting() {
        const START: &str = "bytes=0-1048575";
        const REST: &str = "bytes=12-1048587";
        let server = serve(
            Router::new()
                .route(
                    "/main",
                    get(|h: HeaderMap| async move {
                        assert_eq!(h[header::REFERER], "https://www.bilibili.com/");
                        if h[header::RANGE] == START {
                            (
                                StatusCode::PARTIAL_CONTENT,
                                [(header::CONTENT_RANGE, "bytes 0-11/16")],
                                "0000ftypM4A ",
                            )
                        } else {
                            // 中途返回 200，不能把整文件追加到已有前缀后。
                            (
                                StatusCode::OK,
                                [(header::CONTENT_TYPE, "audio/mp4")],
                                "0000ftypM4A full",
                            )
                        }
                    }),
                )
                .route(
                    "/backup",
                    get(|h: HeaderMap| async move {
                        assert_eq!(h[header::RANGE], REST);
                        (
                            StatusCode::PARTIAL_CONTENT,
                            [(header::CONTENT_RANGE, "bytes 12-15/16")],
                            "data",
                        )
                    }),
                ),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("歌曲.m4a");
        fs::write(&original, b"existing").unwrap();
        let mut progress = vec![];
        let urls = vec![format!("{server}/main"), format!("{server}/backup")];
        let path = save_audio(dir.path(), "歌曲", urls, |p| progress.push(p))
            .await
            .unwrap();
        assert_eq!(path, dir.path().join("歌曲 (1).m4a"));
        assert_eq!(fs::read(path).unwrap(), b"0000ftypM4A data");
        assert_eq!(fs::read(original).unwrap(), b"existing");
        assert_eq!(progress.last(), Some(&100));
        assert!(progress.windows(2).all(|p| p[0] < p[1]));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn rejects_invalid_or_incomplete_content_and_cleans_up() {
        let server = serve(
            Router::new()
                .route("/html", get(|| async { "<html>error</html>" }))
                .route(
                    "/short",
                    get(|| async {
                        (
                            StatusCode::PARTIAL_CONTENT,
                            [(header::CONTENT_RANGE, "bytes 0-15/16")],
                            "0000ftyp",
                        )
                    }),
                )
                .route(
                    "/partial",
                    get(|| async {
                        (
                            StatusCode::PARTIAL_CONTENT,
                            [(header::CONTENT_RANGE, "bytes 0-7/16")],
                            "0000ftyp",
                        )
                    }),
                )
                .route("/whole", get(|| async { "0000ftypM4A data" })),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        for endpoint in ["html", "short", "partial"] {
            let urls = vec![format!("{server}/{endpoint}?token=redacted")];
            let err = save_audio(dir.path(), "歌曲", urls, |p| assert!(p < 100))
                .await
                .unwrap_err();
            assert!(!err.contains("redacted"));
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        }
        let path = save_audio(dir.path(), "歌曲", vec![format!("{server}/whole")], |_| {})
            .await
            .unwrap();
        assert_eq!(fs::read(path).unwrap(), b"0000ftypM4A data");
    }
}
