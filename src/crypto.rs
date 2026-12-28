//! 加密原语（纯 Rust，零外部依赖）：SHA-256、HMAC-SHA256、随机数。
//!
//! 用于 IPC 握手鉴权（[`crate::ipc`]）与包管理签名校验（[`crate::pkgmgr`]）。
//! 不依赖 `ring`/OpenSSL，避免 NDK target 下的链接不确定性。

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn rotr(x: u32, n: u32) -> u32 {
    x.rotate_right(n)
}

/// 增量 SHA-256 摘要器：只保留 64 字节块缓冲与 8 个字状态，
/// 内存占用与输入长度无关，适合大文件逐块校验。
#[derive(Debug, Clone)]
pub struct Sha256Hasher {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Default for Sha256Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256Hasher {
    pub fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    /// 吸收任意长度分片；满 64 字节即压缩，不缓存完整输入。
    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    /// 补填充并输出 32 字节摘要。
    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut out = [0u8; 32];
        for i in 0..8 {
            out[i * 4..i * 4 + 4].copy_from_slice(&self.h[i].to_be_bytes());
        }
        out
    }

    fn compress(&mut self, chunk: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = rotr(w[i - 15], 7) ^ rotr(w[i - 15], 18) ^ (w[i - 15] >> 3);
            let s1 = rotr(w[i - 2], 17) ^ rotr(w[i - 2], 19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) = (
            self.h[0], self.h[1], self.h[2], self.h[3], self.h[4], self.h[5], self.h[6], self.h[7],
        );
        for i in 0..64 {
            let s1 = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
        self.h[5] = self.h[5].wrapping_add(f);
        self.h[6] = self.h[6].wrapping_add(g);
        self.h[7] = self.h[7].wrapping_add(hh);
    }
}

/// 计算 SHA-256 摘要（一次性接口；流式场景用 [`Sha256Hasher`]）。
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256Hasher::new();
    h.update(data);
    h.finalize()
}

/// HMAC-SHA256。
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        let d = sha256(key);
        k[..32].copy_from_slice(&d);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = ipad.to_vec();
    inner.extend_from_slice(data);
    let inner_digest = sha256(&inner);
    let mut outer = opad.to_vec();
    outer.extend_from_slice(&inner_digest);
    sha256(&outer)
}

/// 用系统随机数填充 `buf`（libc getrandom）。失败返回 false。
pub fn random_bytes(buf: &mut [u8]) -> bool {
    // P1 修复：getrandom 允许短读且可被信号打断（EINTR），必须循环读满；
    // 一次调用读不满就返回 false 会让 nonce 退化为固定全零（挑战熵归零）。
    let mut off = 0usize;
    while off < buf.len() {
        let n = unsafe {
            libc::getrandom(
                buf[off..].as_mut_ptr() as *mut libc::c_void,
                buf.len() - off,
                0,
            )
        };
        if n < 0 {
            // 经 std 封装读 errno：跨平台一致（Android bionic 为 __errno，
            // glibc 为 __errno_location，直接调用会在 aarch64-android 缺符号）。
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return fill_from_urandom(&mut buf[off..]);
        }
        off += n as usize;
    }
    true
}

/// /dev/urandom 兜底（getrandom 不可用时；Android 恒有此节点）。
fn fill_from_urandom(buf: &mut [u8]) -> bool {
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, buf))
        .is_ok()
}

/// 带 keyId 的验签公钥（Ed25519 32 字节）。
///
/// 轮换期多把公钥并存：签名自带 keyId，验签按 id 选键，旧签名在过渡期
/// 仍可通过；过渡结束后撤下旧键，旧签名即被拒绝。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyKey {
    /// 签名携带的密钥标识（版本化命名即可，不暴露密钥内容）。
    pub id: String,
    /// Ed25519 公钥字节。
    pub bytes: [u8; 32],
}

/// keyId → 公钥表，含一个当前键。未带 keyId 的历史签名按当前键验。
#[derive(Debug, Clone)]
pub struct VerifyKeyRing {
    keys: Vec<VerifyKey>,
    active: String,
}

impl VerifyKeyRing {
    /// 以当前键构造密钥环。
    pub fn new(id: &str, bytes: [u8; 32]) -> Self {
        Self {
            keys: vec![VerifyKey {
                id: id.to_string(),
                bytes,
            }],
            active: id.to_string(),
        }
    }

    /// 增加候选键（轮换第一步：新键可验，但新签名仍用当前键）。
    /// 同 id 重复添加视为替换。
    pub fn add(&mut self, id: &str, bytes: [u8; 32]) {
        let entry = VerifyKey {
            id: id.to_string(),
            bytes,
        };
        if let Some(slot) = self.keys.iter_mut().find(|k| k.id == id) {
            *slot = entry;
        } else {
            self.keys.push(entry);
        }
    }

    /// 切换当前键（轮换第二步：之后签发的签名用此键，旧键仍可验）。
    /// id 不存在时返回 false，不改变状态。
    pub fn activate(&mut self, id: &str) -> bool {
        if self.keys.iter().any(|k| k.id == id) {
            self.active = id.to_string();
            true
        } else {
            false
        }
    }

    /// 撤下旧键（轮换第三步：过渡期结束后旧签名不再接受）。
    /// 当前键不可撤；返回是否真的移除了键。
    pub fn retire(&mut self, id: &str) -> bool {
        if id == self.active {
            return false;
        }
        let before = self.keys.len();
        self.keys.retain(|k| k.id != id);
        self.keys.len() != before
    }

    /// 当前键的 keyId。
    pub fn active_id(&self) -> &str {
        &self.active
    }

    /// 按键 id 取公钥。
    pub fn get(&self, id: &str) -> Option<&[u8; 32]> {
        self.keys.iter().find(|k| k.id == id).map(|k| &k.bytes)
    }

    /// 按签名携带的 id 选键；`None` 表示历史签名未带 id，用当前键。
    pub fn select(&self, id: Option<&str>) -> Option<&[u8; 32]> {
        match id {
            Some(id) => self.get(id),
            None => self.get(&self.active),
        }
    }

    /// 密钥数量（过渡期应大于 1）。
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// 密钥环是否为空（正常构造恒为 false）。
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

/// 生成 16 字节十六进制 nonce 字符串。
pub fn nonce_hex() -> String {
    let mut b = [0u8; 16];
    if !random_bytes(&mut b) {
        // 理论上不可达（getrandom + urandom 双保险）；宁可短 nonce 也绝不固定全零。
        return String::new();
    }
    b.iter().map(|x| format!("{:02x}", x)).collect::<String>()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{:02x}", b)).collect()
    }

    // ===== SHA-256 NIST FIPS 180-2 / 标准测试向量 =====

    #[test]
    fn sha256_empty() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn sha256_abc() {
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sha256_448bit_single_block_boundary() {
        // 56 字节（448-bit）：padding 恰好占满一个额外块，验证块边界处理
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn sha256_896bit_multi_block() {
        // 112 字节（896-bit）双块消息
        let m = concat!(
            "abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmno",
            "ijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"
        );
        assert_eq!(
            hex(&sha256(m.as_bytes())),
            "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1"
        );
    }

    #[test]
    fn sha256_million_a() {
        // 百万 'a'：验证长输入的多块累计正确性
        assert_eq!(
            hex(&sha256(&vec![b'a'; 1_000_000])),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn sha256_55byte_padding_edge() {
        // 55 字节：0x80 恰好是最后可用 padding 字节（55+1+8=64，单块收尾）
        let m = b"0123456789012345678901234567890123456789012345678901234";
        assert_eq!(m.len(), 55);
        assert_eq!(
            hex(&sha256(m)),
            "f34d5a0f80c0cbf84c8c0b90218c22637abd199965249da736a20143c8c9c9d9"
        );
    }

    // ===== HMAC-SHA256 RFC 4231 测试向量 =====

    #[test]
    fn hmac_rfc4231_case1() {
        let mac = hmac_sha256(&[0x0bu8; 20], b"Hi There");
        assert_eq!(
            hex(&mac),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn hmac_rfc4231_case2() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn hmac_rfc4231_case3() {
        let mac = hmac_sha256(&[0xaau8; 20], &[0xddu8; 50]);
        assert_eq!(
            hex(&mac),
            "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe"
        );
    }

    #[test]
    fn hmac_rfc4231_case6_oversize_key() {
        // 131 字节 key：验证 key > 64 走 sha256(key) 再填充的分支
        let mac = hmac_sha256(
            &[0xaau8; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        assert_eq!(
            hex(&mac),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn key_ring_rotation() {
        let k1 = [1u8; 32];
        let k2 = [2u8; 32];
        let mut ring = VerifyKeyRing::new("k1", k1);
        assert_eq!(ring.active_id(), "k1");
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.select(None), Some(&k1));
        assert_eq!(ring.select(Some("k1")), Some(&k1));
        assert_eq!(ring.select(Some("k2")), None);

        // 第一步：新键上线但仍用当前键签发。
        ring.add("k2", k2);
        assert_eq!(ring.len(), 2);
        assert_eq!(ring.select(None), Some(&k1));
        assert_eq!(ring.select(Some("k2")), Some(&k2));

        // 第二步：切换当前键，旧 keyId 的签名仍可验。
        assert!(ring.activate("k2"));
        assert_eq!(ring.active_id(), "k2");
        assert_eq!(ring.select(None), Some(&k2));
        assert_eq!(ring.select(Some("k1")), Some(&k1));
        assert!(!ring.activate("missing"));

        // 第三步：撤下旧键，旧签名被拒绝；当前键不可撤。
        assert!(!ring.retire("k2"), "当前键不应被撤");
        assert!(ring.retire("k1"));
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.select(Some("k1")), None);
        assert!(!ring.retire("k1"), "重复撤下应返回 false");
        assert_eq!(ring.select(None), Some(&k2));
    }

    #[test]
    fn random_bytes_smoke() {
        let mut a = [0u8; 32];
        assert!(random_bytes(&mut a));
        let mut b = [0u8; 32];
        assert!(random_bytes(&mut b));
        // 连续两次取随机数完全相同的概率可忽略
        assert_ne!(a, b);
    }

    #[test]
    fn sha256_hasher_streaming_matches_oneshot() {
        let data: Vec<u8> = (0..3000u32).map(|i| (i * 13 + 5) as u8).collect();
        let oneshot = sha256(&data);
        // 覆盖空块、1 字节、55/56/63/64/65 等填充与块边界
        for step in [1usize, 3, 7, 55, 56, 63, 64, 65, 127, 128, 1000, 4096] {
            let mut h = Sha256Hasher::new();
            for chunk in data.chunks(step) {
                h.update(chunk);
            }
            assert_eq!(h.finalize(), oneshot, "chunk size {} 不一致", step);
        }
        assert_eq!(Sha256Hasher::new().finalize(), sha256(b""));
        let mut h = Sha256Hasher::new();
        h.update(&[]);
        assert_eq!(h.finalize(), sha256(b""));
    }
}
