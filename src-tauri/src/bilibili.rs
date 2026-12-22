//! 内容源适配器：B 站元信息与媒体地址解析。
//! 隔离平台接口变化，只暴露内部数据结构；匿名访问 + 概率性 -400 有限重试。

use regex::Regex;
use serde::Serialize;
use std::sync::OnceLock;
use std::time::Duration;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

pub(crate) fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(UA)
            // WAF 实测（2026-09-18，详见 docs/m0-findings.md §2.1）：api.bilibili.com
            // 会拦截「Referer=www.bilibili.com 但非浏览器指纹」的请求，返回 HTML 错误页。
            // demo（undici）能匿名直调正是因为全程只带 UA、不带 Referer。
            .http1_only() // HTTP/2 同样被拦（curl A/B 实测），固定 HTTP/1.1
            .timeout(Duration::from_secs(15))
            .build()
            .expect("reqwest client")
    })
}

/// 接口错误码转人话（登录态接口的 -101/-111 在这里统一翻译）
fn json_err(v: &serde_json::Value) -> String {
    match v["code"].as_i64() {
        Some(-101) => "登录已过期，请重新扫码".into(),
        Some(-111) => "登录校验失败，请重新扫码".into(),
        Some(-403) => "没有访问权限".into(),
        Some(-404) => "内容不存在或已失效".into(),
        Some(11010) => "内容不存在或已失效".into(),
        Some(c) => format!("接口返回 {c}: {}", v["message"].as_str().unwrap_or("未知错误")),
        None => "响应格式异常".into(),
    }
}

/// 带登录态的 GET（Cookie 可选）：单次请求，错误码直接透传（-101 过期必须如实上报，
/// 不能像匿名接口那样盲目重试）。fav/passport 系列共用。
pub(crate) async fn api_json(url: &str, cookie: Option<&str>) -> Result<serde_json::Value, String> {
    let mut req = client().get(url);
    if let Some(c) = cookie {
        req = req.header(reqwest::header::COOKIE, c);
    }
    let resp = req.send().await.map_err(|e| format!("网络请求失败: {e}"))?;
    let v: serde_json::Value = resp.json().await.map_err(|e| format!("响应解析失败: {e}"))?;
    if v["code"].as_i64() == Some(0) {
        return Ok(v);
    }
    // 概率性 -400（匿名接口同款风控）：有限重试
    if v["code"].as_i64() == Some(-400) {
        for _ in 0..2 {
            tokio::time::sleep(Duration::from_millis(800)).await;
            let mut req = client().get(url);
            if let Some(c) = cookie {
                req = req.header(reqwest::header::COOKIE, c);
            }
            let resp = req.send().await.map_err(|e| format!("网络请求失败: {e}"))?;
            let v: serde_json::Value = resp.json().await.map_err(|e| format!("响应解析失败: {e}"))?;
            if v["code"].as_i64() == Some(0) {
                return Ok(v);
            }
            if v["code"].as_i64() != Some(-400) {
                return Err(json_err(&v));
            }
        }
        return Err("接口返回 -400（已重试）".into());
    }
    Err(json_err(&v))
}

/// 带登录态的 POST（表单）：收藏夹新建 / 收藏视频等写操作，csrf 参数由调用方携带
pub(crate) async fn api_form(
    url: &str,
    cookie: &str,
    form: &[(&str, String)],
) -> Result<serde_json::Value, String> {
    let resp = client()
        .post(url)
        .header(reqwest::header::COOKIE, cookie)
        .form(form)
        .send()
        .await
        .map_err(|e| format!("网络请求失败: {e}"))?;
    let v: serde_json::Value = resp.json().await.map_err(|e| format!("响应解析失败: {e}"))?;
    if v["code"].as_i64() == Some(0) {
        Ok(v)
    } else {
        Err(json_err(&v))
    }
}

/// 接口调用：匿名 + 概率性 -400 有限重试（见 docs/m0-findings.md §2.1）。
/// 内容类永久错误（-404/-403/11010）直接按人话返回——重试不会让删除的稿件复活，
/// 白等 3×800ms 只会让用户以为卡死。
async fn bili_json(url: &str) -> Result<serde_json::Value, String> {
    let mut last_code = 0i64;
    let mut last = String::new();
    for i in 1..=4 {
        let resp = client()
            .get(url)
            // 注意：不要加 Referer——带 Referer 的非浏览器请求会被 WAF 拦截（§2.1）
            .send()
            .await
            .map_err(|e| format!("网络请求失败: {}", e.without_url()))?;
        let v: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("响应解析失败: {}", e.without_url()))?;
        let code = v["code"].as_i64();
        if code == Some(0) {
            return Ok(v);
        }
        last_code = code.unwrap_or(-1);
        last = format!(
            "{} {}",
            last_code,
            v["message"].as_str().unwrap_or("未知错误")
        );
        if matches!(code, Some(-404) | Some(-403) | Some(11010)) {
            return Err(json_err(&v));
        }
        if i < 4 {
            tokio::time::sleep(Duration::from_millis(800)).await;
        }
    }
    // -400 双关（2026-10-14 实测 + m0 §2.2 诊断建议）：不存在的 bvid 与概率性风控
    // 同为 -400，无法区分。耗尽重试后两种可能都要告知，用户才知道先检查链接
    if last_code == -400 {
        return Err("请求被拒绝（-400）：链接可能无效，也可能触发 B 站风控，请检查链接或稍后重试".into());
    }
    Err(format!("接口返回 {last}（已重试 4 次）"))
}

pub fn extract_bvid(input: &str) -> Result<String, String> {
    let re = Regex::new(r"BV[0-9A-Za-z]{10}").unwrap();
    re.find(input)
        .map(|m| m.as_str().to_string())
        .ok_or_else(|| "输入中没有找到合法的 BV 号".to_string())
}

// ---------- 内部数据结构（serde 序列化为 camelCase 供前端使用） ----------

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PageInfo {
    pub page: u64,
    pub part: String,
    pub cid: u64,
    pub duration: u64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct EpisodeInfo {
    pub bvid: String,
    pub cid: u64,
    pub title: String,
    pub duration: u64,
    pub cover: String,
    pub owner: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SeasonInfo {
    pub title: String,
    pub episodes: Vec<EpisodeInfo>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ViewInfo {
    pub bvid: String,
    pub aid: u64, // 稿件 id：收藏写回（fav/resource/deal 的 rid）必需
    pub title: String,
    pub owner: String,
    pub cover: String,
    pub duration: u64,
    pub pages: Vec<PageInfo>,
    pub season: Option<SeasonInfo>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct StreamItem {
    pub key: String,
    pub id: u64,
    pub codecs: String,
    pub bandwidth: u64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct VideoItem {
    pub codecs: String,
    pub width: u64,
    pub height: u64,
    pub bandwidth: u64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct StreamsInfo {
    pub audio: Vec<StreamItem>,
    pub video: Vec<VideoItem>,
}

// ---------- 解析 ----------

pub async fn view(bvid: &str) -> Result<ViewInfo, String> {
    let v = bili_json(&format!(
        "https://api.bilibili.com/x/web-interface/view?bvid={bvid}"
    ))
    .await?;
    let d = &v["data"];
    let cover = d["pic"].as_str().unwrap_or_default().replacen("http:", "https:", 1);
    let pages: Vec<PageInfo> = d["pages"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|p| PageInfo {
                    page: p["page"].as_u64().unwrap_or(1),
                    part: p["part"].as_str().unwrap_or("P1").to_string(),
                    cid: p["cid"].as_u64().unwrap_or(0),
                    duration: p["duration"].as_u64().unwrap_or(0),
                })
                .collect()
        })
        .filter(|v: &Vec<PageInfo>| !v.is_empty())
        .unwrap_or_else(|| {
            vec![PageInfo {
                page: 1,
                part: d["title"].as_str().unwrap_or("P1").to_string(),
                cid: d["cid"].as_u64().unwrap_or(0),
                duration: d["duration"].as_u64().unwrap_or(0),
            }]
        });
    let season = d["ugc_season"].as_object().map(|s| SeasonInfo {
        title: s["title"].as_str().unwrap_or("合集").to_string(),
        episodes: s["sections"]
            .as_array()
            .map(|secs| {
                secs.iter()
                    .flat_map(|sec| sec["episodes"].as_array().cloned().unwrap_or_default())
                    .filter_map(|e| {
                        let bvid = e["bvid"].as_str()?.to_string();
                        let cid = e["cid"].as_u64()?;
                        // 各集自己的元数据在 arc 子对象里（episodes 顶层没有 duration/pic/owner）
                        Some(EpisodeInfo {
                            bvid,
                            cid,
                            title: e["title"].as_str().unwrap_or("未命名").to_string(),
                            duration: e["arc"]["duration"]
                                .as_u64()
                                .or_else(|| e["duration"].as_u64())
                                .unwrap_or(0),
                            cover: e["arc"]["pic"]
                                .as_str()
                                .unwrap_or_default()
                                .replacen("http:", "https:", 1),
                            owner: e["arc"]["owner"]["name"].as_str().unwrap_or_default().to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
    });
    Ok(ViewInfo {
        bvid: d["bvid"].as_str().unwrap_or(bvid).to_string(),
        aid: d["aid"].as_u64().unwrap_or(0),
        title: d["title"].as_str().unwrap_or("未知标题").to_string(),
        owner: d["owner"]["name"].as_str().unwrap_or("未知 UP 主").to_string(),
        cover,
        duration: d["duration"].as_u64().unwrap_or(0),
        pages,
        season,
    })
}

async fn resolve_dash(bvid: &str, cid: u64) -> Result<serde_json::Value, String> {
    let mut v = bili_json(&format!(
        "https://api.bilibili.com/x/player/playurl?bvid={bvid}&cid={cid}&qn=64&fnval=16"
    ))
    .await?;
    if v["data"]["dash"].is_null() {
        return Err("该内容未返回 DASH 分轨（可能不支持或需要登录）".into());
    }
    Ok(v["data"]["dash"].take())
}

fn audio_tracks(dash: &serde_json::Value) -> Vec<&serde_json::Value> {
    let mut tracks: Vec<_> = dash["audio"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["baseUrl"].as_str().is_some_and(|url| !url.is_empty()))
        .collect();
    tracks.sort_by_key(|s| std::cmp::Reverse(s["bandwidth"].as_u64().unwrap_or(0)));
    tracks
}

fn audio_urls(track: &serde_json::Value) -> Vec<String> {
    let backup = track["backupUrl"].as_array().into_iter().flatten();
    std::iter::once(&track["baseUrl"])
        .chain(backup)
        .filter_map(|url| url.as_str().map(str::to_owned))
        .collect()
}

/// 下载只取一个兼容 M4A 的音轨，临时地址不注册到播放代理。
pub(crate) async fn download_urls(bvid: &str, cid: u64) -> Result<Vec<String>, String> {
    let dash = resolve_dash(bvid, cid).await?;
    audio_tracks(&dash)
        .into_iter()
        .find(|s| s["codecs"].as_str().is_some_and(|codec| codec.starts_with("mp4a")))
        .map(audio_urls)
        .ok_or_else(|| "未找到可下载的 M4A 音轨".into())
}

/// 解析 DASH 分轨：音频轨注册进代理注册表（官方镜像候选优先），视频轨仅作展示。
pub async fn streams(bvid: &str, cid: u64) -> Result<StreamsInfo, String> {
    let dash = resolve_dash(bvid, cid).await?;
    let mut audio: Vec<StreamItem> = Vec::new();
    for s in audio_tracks(&dash) {
        let key = crate::proxy::register(audio_urls(s), "audio");
        audio.push(StreamItem {
            key,
            id: s["id"].as_u64().unwrap_or(0),
            codecs: s["codecs"].as_str().unwrap_or("mp4a.40.2").to_string(),
            bandwidth: s["bandwidth"].as_u64().unwrap_or(0),
        });
    }
    let mut video: Vec<VideoItem> = Vec::new();
    for s in dash["video"].as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
        video.push(VideoItem {
            codecs: s["codecs"].as_str().unwrap_or("").to_string(),
            width: s["width"].as_u64().unwrap_or(0),
            height: s["height"].as_u64().unwrap_or(0),
            bandwidth: s["bandwidth"].as_u64().unwrap_or(0),
        });
    }
    video.sort_by(|a, b| b.bandwidth.cmp(&a.bandwidth));
    if audio.is_empty() {
        return Err("未找到可用的音频轨".into());
    }
    Ok(StreamsInfo { audio, video })
}
