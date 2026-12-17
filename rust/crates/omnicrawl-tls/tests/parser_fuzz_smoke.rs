//! 解析器健壮性冒烟测试：确定性伪随机字节 + 对合法样本做变异，要求不 panic、不越界。
//! 覆盖 omnicrawl-tls 对外暴露的网络输入解析入口。固定种子，可重复运行。

use omnicrawl_tls::hpack::huffman;
use omnicrawl_tls::hpack::{decode_integer, Decoder};
use omnicrawl_tls::http1::{decode_chunked, parse_head};
use omnicrawl_tls::http2::{parse_frame, FrameError};
use omnicrawl_tls::parse::parse_client_hello;

struct XorShift64(u64);

impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }
}

fn exercise_tls_parsers(data: &[u8]) {
    let _ = parse_head(data);
    let _ = decode_chunked(data);
    let _ = parse_frame(data, 16_384);
    let _ = parse_frame(data, 0);
    let _ = parse_client_hello(data);
    let _ = huffman::decode(data);
    let _ = huffman::encode(data);
    for prefix in 1..=8u8 {
        if let Ok((_, consumed)) = decode_integer(data, prefix) {
            assert!(consumed >= 1 && consumed <= data.len());
        }
    }
    // HPACK 头部块解析：随机数据通常很快报错，但不应 panic。
    let mut decoder = Decoder::new(4096);
    let _ = decoder.decode(data);
}

#[test]
fn random_bytes_do_not_panic_tls_parsers() {
    let mut rng = XorShift64(0x9E37_79B9_7F4A_7C15);
    for round in 0..12_000u32 {
        let len = (rng.next() % 192) as usize;
        let data = rng.bytes(len);
        exercise_tls_parsers(&data);
        if round % 500 == 0 {
            let big = rng.bytes(4096);
            exercise_tls_parsers(&big);
        }
    }
}

#[test]
fn mutated_valid_samples_do_not_panic_tls_parsers() {
    // 一组结构上合法的样本：HTTP/2 帧、HTTP/1 响应头与分块体、ClientHello、HPACK 块。
    let h2_frames: Vec<Vec<u8>> = vec![
        vec![0, 0, 5, 0x0, 0x1, 0, 0, 0, 1, b'h', b'e', b'l', b'l', b'o'], // DATA
        vec![0, 0, 1, 0x0, 0x09, 0, 0, 0, 1, 0x00], // 空数据 PADDED
        vec![0, 0, 5, 0x2, 0, 0, 0, 0, 0, 0, 0, 0, 0x00, 0xff], // PRIORITY
        vec![0, 0, 6, 0x4, 0, 0, 0, 0, 0, 0, 0x10, 0x00, 0, 0], // SETTINGS
        vec![0, 0, 8, 0x6, 0x1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], // PING
    ];
    let http1_heads: Vec<Vec<u8>> = vec![
        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-A: b\r\n\r\n".to_vec(),
        b"HTTP/1.1 301 Moved\r\nLocation: /a\r\n\r\nbody".to_vec(),
    ];
    let chunked: Vec<Vec<u8>> = vec![
        b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n".to_vec(),
        b"4;ext=1\r\nbody\r\n0\r\nX-T: 1\r\n\r\n".to_vec(),
    ];
    let hpack_samples: Vec<Vec<u8>> = vec![
        vec![0x82, 0x86, 0x84, 0x41, 0x0f, b'w', b'w', b'w', b'.', b'e', b'x', b'a', b'm', b'p', b'l', b'e', b'.', b'c', b'o', b'm'],
        vec![0x40, 0x0a, b'c', b'u', b's', b't', b'o', b'm', b'-', b'k', b'e', b'y', 0x03, b'a', b'b', b'c'],
    ];

    let mut rng = XorShift64(0xD1B5_4A32_D192_ED03);
    let seeds: Vec<&Vec<u8>> = h2_frames
        .iter()
        .chain(http1_heads.iter())
        .chain(chunked.iter())
        .chain(hpack_samples.iter())
        .collect();

    for seed in seeds {
        for _ in 0..2500 {
            let mut data = seed.clone();
            let mutations = 1 + (rng.next() % 3) as usize;
            for _ in 0..mutations {
                match rng.next() % 4 {
                    0 => {
                        if !data.is_empty() {
                            let idx = (rng.next() as usize) % data.len();
                            data[idx] = rng.next() as u8;
                        }
                    }
                    1 => data.push(rng.next() as u8),
                    2 => {
                        if !data.is_empty() {
                            data.truncate((rng.next() as usize) % data.len());
                        }
                    }
                    _ => {
                        if !data.is_empty() {
                            let idx = (rng.next() as usize) % data.len();
                            data.remove(idx);
                        }
                    }
                }
            }
            exercise_tls_parsers(&data);
            // 额外检查：parse_frame 成功时必须给出合法的消费长度。
            if let Ok((_, consumed)) = parse_frame(&data, 16_384) {
                assert!(consumed >= 9 && consumed <= data.len());
            }
            if let Err(FrameError::BadLength { len, .. }) = parse_frame(&data, 16_384) {
                let _ = len; // 仅触发格式化/构造路径
            }
        }
    }
}