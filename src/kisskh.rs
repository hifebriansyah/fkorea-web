use reqwest::header::{HeaderMap, HeaderValue, REFERER, USER_AGENT};
use serde::{Deserialize, Serialize};
use std::time::Duration;

const BASE_URL: &str = "https://kisskh.do/api";
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub const VI_GUID: &str = "62f176f3bb1b5b8e70e39932ad34a0c7";
pub const SUB_GUID: &str = "VgV52sWhwvBSf8BsM3BRY9weWiiCbtGp";
const APP_VER: &str = "2.8.10";
const PLATFORM_VER: &str = "4830201";
const APP_NAME: &str = "kisskh";
const SALT: &str = "mg3c3b04ba";

const ROUND_KEYS: [u32; 44] = [
    0x4f6b_daa3, 0x9e2f_8cb0, 0x7f5e_722d, 0x9ede_f314,
    0x5366_20a8, 0xcd49_ac18, 0xb217_de35, 0x2cc9_2d21,
    0x8cbe_ddd9, 0x41f7_71c1, 0xf3e0_aff4, 0xdf29_82d5,
    0x2dad_de47, 0x6c5a_af86, 0x9fba_0072, 0x4093_82a7,
    0xf9be_824e, 0x95e4_2dc8, 0x0a5e_2dba, 0x4acd_af1d,
    0x54c7_2698, 0xc123_0b50, 0xcb7d_26ea, 0x81b0_89f7,
    0x9360_4e94, 0x5243_45c4, 0x993e_632e, 0x188e_ead9,
    0xcae7_7b39, 0x98a4_3efd, 0x019a_5dd3, 0x1914_b70a,
    0xb04e_1ced, 0x28ea_2210, 0x2970_7fc3, 0x3064_c8c9,
    0xe8a6_c1e9, 0xc04c_e3f9, 0xe93c_9c3a, 0xd958_54f3,
    0xb486_ccdc, 0x74ca_2f25, 0x9df6_b31f, 0x44ae_e7ec,
];

const IV: [u32; 4] = [0x0150_4af3, 0x56e6_19cf, 0x2e42_bba6, 0x8c3f_70f9];

struct AesTables {
    sbox: [u8; 256],
    t0: [u32; 256],
    t1: [u32; 256],
    t2: [u32; 256],
    t3: [u32; 256],
}

fn build_tables() -> AesTables {
    let mut d = [0u32; 256];
    for (i, item) in d.iter_mut().enumerate() {
        let v = i as u32;
        *item = if i < 0x80 { v << 1 } else { (v << 1) ^ 0x11b };
    }
    let mut sbox = [0u8; 256];
    let mut t0 = [0u32; 256];
    let mut t1 = [0u32; 256];
    let mut t2 = [0u32; 256];
    let mut t3 = [0u32; 256];
    let mut p = 0usize;
    let mut q = 0usize;
    for _ in 0..256 {
        let qq = q as u32;
        let mut x = qq ^ (qq << 1) ^ (qq << 2) ^ (qq << 3) ^ (qq << 4);
        x = ((x >> 8) ^ (x & 0xff) ^ 0x63) & 0xff;
        sbox[p] = x as u8;
        let x2 = d[p] as usize;
        let x4 = d[x2] as usize;
        let x8 = d[x4] as usize;
        let t = (0x101 * d[x as usize]) ^ (0x101_0100 * x);
        t0[p] = t.rotate_left(24);
        t1[p] = t.rotate_left(16);
        t2[p] = t.rotate_left(8);
        t3[p] = t;
        if p != 0 {
            p = x2 ^ d[d[d[x8 ^ x2] as usize] as usize] as usize;
            q ^= d[d[q] as usize] as usize;
        } else {
            p = 1;
            q = 1;
        }
    }
    AesTables { sbox, t0, t1, t2, t3 }
}

fn js_hash(s: &str) -> i64 {
    let mut h: i64 = 0;
    for b in s.bytes() {
        h = ((h as i32).wrapping_shl(5) as i64) - h + (b as i64);
    }
    h
}

/// Generate the `kkey` token required by kisskh's Episode and Sub APIs.
pub fn make_key(ep_id: u64, guid: &str) -> String {
    let mut parts = vec![
        String::new(),
        ep_id.to_string(),
        String::new(),
        SALT.to_string(),
        APP_VER.to_string(),
        guid.to_string(),
        PLATFORM_VER.to_string(),
        APP_NAME.to_string(),
        APP_NAME.to_string(),
        APP_NAME.to_string(),
        APP_NAME.to_string(),
        APP_NAME.to_string(),
        APP_NAME.to_string(),
        "00".to_string(),
        String::new(),
    ];
    let hash = js_hash(&parts.join("|"));
    parts.insert(1, hash.to_string());
    let mut plain = parts.join("|").into_bytes();
    let pad = 16 - (plain.len() % 16);
    plain.resize(plain.len() + pad, pad as u8);

    let mut words: Vec<u32> = plain
        .chunks_exact(4)
        .map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]]))
        .collect();

    let tbl = build_tables();
    for blk in (0..words.len()).step_by(4) {
        let prev = if blk == 0 {
            IV
        } else {
            [words[blk - 4], words[blk - 3], words[blk - 2], words[blk - 1]]
        };
        for j in 0..4 {
            words[blk + j] ^= prev[j];
        }
        let mut s0 = words[blk] ^ ROUND_KEYS[0];
        let mut s1 = words[blk + 1] ^ ROUND_KEYS[1];
        let mut s2 = words[blk + 2] ^ ROUND_KEYS[2];
        let mut s3 = words[blk + 3] ^ ROUND_KEYS[3];
        let mut c = 4;
        for _ in 1..10 {
            let ns0 = tbl.t0[(s0 >> 24) as usize]
                ^ tbl.t1[((s1 >> 16) & 0xff) as usize]
                ^ tbl.t2[((s2 >> 8) & 0xff) as usize]
                ^ tbl.t3[(s3 & 0xff) as usize]
                ^ ROUND_KEYS[c];
            c += 1;
            let ns1 = tbl.t0[(s1 >> 24) as usize]
                ^ tbl.t1[((s2 >> 16) & 0xff) as usize]
                ^ tbl.t2[((s3 >> 8) & 0xff) as usize]
                ^ tbl.t3[(s0 & 0xff) as usize]
                ^ ROUND_KEYS[c];
            c += 1;
            let ns2 = tbl.t0[(s2 >> 24) as usize]
                ^ tbl.t1[((s3 >> 16) & 0xff) as usize]
                ^ tbl.t2[((s0 >> 8) & 0xff) as usize]
                ^ tbl.t3[(s1 & 0xff) as usize]
                ^ ROUND_KEYS[c];
            c += 1;
            let ns3 = tbl.t0[(s3 >> 24) as usize]
                ^ tbl.t1[((s0 >> 16) & 0xff) as usize]
                ^ tbl.t2[((s1 >> 8) & 0xff) as usize]
                ^ tbl.t3[(s2 & 0xff) as usize]
                ^ ROUND_KEYS[c];
            c += 1;
            s0 = ns0;
            s1 = ns1;
            s2 = ns2;
            s3 = ns3;
        }
        words[blk] = ((tbl.sbox[(s0 >> 24) as usize] as u32) << 24
            | (tbl.sbox[((s1 >> 16) & 0xff) as usize] as u32) << 16
            | (tbl.sbox[((s2 >> 8) & 0xff) as usize] as u32) << 8
            | (tbl.sbox[(s3 & 0xff) as usize] as u32))
            ^ ROUND_KEYS[c];
        c += 1;
        words[blk + 1] = ((tbl.sbox[(s1 >> 24) as usize] as u32) << 24
            | (tbl.sbox[((s2 >> 16) & 0xff) as usize] as u32) << 16
            | (tbl.sbox[((s3 >> 8) & 0xff) as usize] as u32) << 8
            | (tbl.sbox[(s0 & 0xff) as usize] as u32))
            ^ ROUND_KEYS[c];
        c += 1;
        words[blk + 2] = ((tbl.sbox[(s2 >> 24) as usize] as u32) << 24
            | (tbl.sbox[((s3 >> 16) & 0xff) as usize] as u32) << 16
            | (tbl.sbox[((s0 >> 8) & 0xff) as usize] as u32) << 8
            | (tbl.sbox[(s1 & 0xff) as usize] as u32))
            ^ ROUND_KEYS[c];
        c += 1;
        words[blk + 3] = ((tbl.sbox[(s3 >> 24) as usize] as u32) << 24
            | (tbl.sbox[((s0 >> 16) & 0xff) as usize] as u32) << 16
            | (tbl.sbox[((s1 >> 8) & 0xff) as usize] as u32) << 8
            | (tbl.sbox[(s2 & 0xff) as usize] as u32))
            ^ ROUND_KEYS[c];
    }

    let mut hex = String::with_capacity(words.len() * 8);
    for w in words {
        use std::fmt::Write;
        let _ = write!(hex, "{w:08X}");
    }
    hex
}

#[derive(Debug, Deserialize)]
pub struct SearchResult {
    pub id: u64,
    pub title: String,
    #[serde(rename = "episodesCount", default)]
    pub episodes_count: u64,
    #[serde(default)]
    pub thumbnail: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ListPage {
    data: Vec<SearchResult>,
}

#[derive(Debug, Deserialize)]
pub struct DramaDetail {
    pub id: u64,
    pub title: String,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub country: Option<String>,
    #[serde(rename = "releaseDate", default)]
    pub release_date: Option<String>,
    #[serde(default)]
    pub episodes: Vec<EpisodeItem>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EpisodeItem {
    pub id: u64,
    pub number: f64,
    /// How many subtitle languages there are. New episodes start with none.
    #[serde(default)]
    pub sub: u64,
}

#[derive(Debug, Deserialize)]
pub struct EpisodeStream {
    #[serde(rename = "Video", default)]
    pub video: Option<String>,
    #[serde(rename = "Video_tmp", default)]
    pub video_tmp: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Subtitle {
    pub src: String,
    #[serde(default)]
    pub land: String,
}

/// The order of the Korean list.
#[derive(Clone, Copy)]
pub enum Order {
    Popular = 1,
    Newest = 2,
}

pub struct Client {
    pub http: reqwest::Client,
}

impl Client {
    pub fn new() -> Result<Self, reqwest::Error> {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(UA));
        headers.insert(REFERER, HeaderValue::from_static("https://kisskh.do/"));
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self { http })
    }

    /// Everything on the site: also anime, films and dramas of other countries.
    pub async fn search(&self, query: &str) -> Result<Vec<SearchResult>, reqwest::Error> {
        self.search_type(query, "0").await
    }

    /// Asian series (1) and films (2) only.
    pub async fn search_dramas(&self, query: &str) -> Result<Vec<SearchResult>, reqwest::Error> {
        let (series, films) =
            tokio::try_join!(self.search_type(query, "1"), self.search_type(query, "2"))?;
        Ok(series.into_iter().chain(films).collect())
    }

    /// Korean series.
    pub async fn korean(&self, order: Order) -> Result<Vec<SearchResult>, reqwest::Error> {
        let order = (order as u8).to_string();
        let page: ListPage = self
            .http
            .get(format!("{BASE_URL}/DramaList/List"))
            .query(&[
                ("page", "1"),
                ("type", "1"),
                ("sub", "0"),
                ("country", "2"),
                ("status", "0"),
                ("order", order.as_str()),
                ("pageSize", "48"),
            ])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(page.data)
    }

    async fn search_type(&self, query: &str, kind: &str) -> Result<Vec<SearchResult>, reqwest::Error> {
        self.http
            .get(format!("{BASE_URL}/DramaList/Search"))
            .query(&[("q", query), ("type", kind)])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }

    pub async fn drama(&self, id: u64) -> Result<DramaDetail, reqwest::Error> {
        self.http
            .get(format!("{BASE_URL}/DramaList/Drama/{id}"))
            .query(&[("isq", "false")])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }

    pub async fn subtitles(&self, ep_id: u64) -> Result<Vec<Subtitle>, reqwest::Error> {
        let req = self
            .http
            .get(format!("{BASE_URL}/Sub/{ep_id}"))
            .query(&[("kkey", make_key(ep_id, SUB_GUID))]);
        patient(req).await?.json().await
    }

    pub async fn episode_stream(&self, ep_id: u64) -> Result<EpisodeStream, reqwest::Error> {
        let kkey = make_key(ep_id, VI_GUID);
        let req = self
            .http
            .get(format!("{BASE_URL}/DramaList/Episode/{ep_id}.png"))
            .query(&[
                ("err", "false"),
                ("ts", "null"),
                ("time", "null"),
                ("kkey", kkey.as_str()),
            ]);
        patient(req).await?.json().await
    }
}

/// kisskh allows only a few of these requests a minute: waits and asks again.
async fn patient(req: reqwest::RequestBuilder) -> Result<reqwest::Response, reqwest::Error> {
    for wait in [5, 15, 45] {
        let Some(copy) = req.try_clone() else { break };
        let resp = copy.send().await?;
        if resp.status() != reqwest::StatusCode::TOO_MANY_REQUESTS {
            return resp.error_for_status();
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
    req.send().await?.error_for_status()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_kisskh_common_js_key() {
        let got = make_key(207851, VI_GUID);
        assert_eq!(
            got,
            "D8488D6F1E08577D3BF084A7F84C5AD75D46D0968181F3475E5AC9A9EB34D6E8\
             1A588DB522F67C7CAC851898127C9363AD31A43132EA72525AA7F5CF04614B84\
             816C0C49D561050C20CC05BA7361AA0CF661A2EE45CB68E7608E297CE4D57CE1\
             061EEA801CB3725BCDDB03357B9A0F7539817FB0545C4D2A3136686828BC4063"
        );
    }
}
