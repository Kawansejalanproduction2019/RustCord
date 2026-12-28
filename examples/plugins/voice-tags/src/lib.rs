//! Voice Tags: a RustCord external plugin (API v2, `decorate.voice`).
//!
//! It reproduces the built-in voice-row decoration through the plugin API:
//! the worn server tag as a chip beside the name, and how long the person
//! has been in the channel as a label — only where the host knows the
//! join (observed live, or restored from an earlier run and confirmed by
//! the snapshot). Where `elapsed_secs` is null (already there when
//! RustCord connected, with no restored time) the label is hidden
//! rather than counting from when RustCord opened. The host draws both; this
//! module only answers the JSON request the host writes at offset 0, with
//! a JSON answer at offset 16384 (the first 16 KiB belongs to the request).
//! Returning the label as `null` is explicit: the "Show elapsed time"
//! setting can turn the built-in label off. Disabling the plugin brings
//! the built-in chip and label back untouched.
//!
//! No dependencies and no allocator: the request shape is fixed by the
//! host, so the few fields needed are read directly.

#![no_std]

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

const INPUT_MAX: usize = 16 * 1024;
const OUTPUT: usize = 16 * 1024;

static mut REQUEST: [u8; INPUT_MAX] = [0; INPUT_MAX];

/// The request bytes the host wrote at offset 0, copied out byte by byte.
/// In WebAssembly linear memory offset 0 is an ordinary readable address,
/// but a Rust slice may not start at a null pointer, so the request is
/// copied into a buffer first; volatile reads keep the copy real.
fn input(len: i32) -> Option<&'static [u8]> {
    if len <= 0 || len as usize > INPUT_MAX {
        return None;
    }
    let len = len as usize;
    unsafe {
        let buffer = core::ptr::addr_of_mut!(REQUEST);
        for i in 0..len {
            (*buffer)[i] = core::ptr::read_volatile(i as *const u8);
        }
        Some(core::slice::from_raw_parts(buffer.cast::<u8>(), len))
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    // Only positions starting with the needle's first byte (a quote, for
    // every key) can match. Comparing a window at every byte instead
    // burned the host's whole fuel budget on a realistic request: a
    // 498-byte request ran out, a 355-byte synthetic one barely fit.
    let last = haystack.len() - needle.len();
    let mut at = 0;
    while at <= last {
        if haystack[at] == needle[0] && &haystack[at..at + needle.len()] == needle {
            return Some(at);
        }
        at += 1;
    }
    None
}

/// The value after `"key":`, with spaces skipped, within `from`.
fn value<'a>(from: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let at = find(from, key)? + key.len();
    let rest = &from[at..];
    let skip = rest.iter().take_while(|b| **b == b' ').count();
    Some(&rest[skip..])
}

fn boolean(from: &[u8], key: &[u8], default: bool) -> bool {
    match value(from, key) {
        Some(rest) if rest.starts_with(b"true") => true,
        Some(rest) if rest.starts_with(b"false") => false,
        _ => default,
    }
}

fn number(from: &[u8], key: &[u8]) -> Option<u64> {
    let rest = value(from, key)?;
    if rest.starts_with(b"null") {
        return None;
    }
    let mut seen = false;
    let mut total: u64 = 0;
    for byte in rest {
        if !byte.is_ascii_digit() {
            break;
        }
        seen = true;
        total = total.saturating_mul(10).saturating_add((byte - b'0') as u64);
    }
    seen.then_some(total)
}

/// Read a JSON string at the start of `rest` into `out`, unescaping it.
/// Returns the byte count written, or `None` for `null`, a non-string, or
/// a string that does not fit (the caller then leaves that part out rather
/// than answering something the host would reject).
fn string(rest: &[u8], out: &mut [u8]) -> Option<usize> {
    if rest.starts_with(b"null") || rest.first() != Some(&b'"') {
        return None;
    }
    let mut written = 0;
    let mut i = 1;
    while i < rest.len() {
        let byte = rest[i];
        i += 1;
        match byte {
            b'"' => return Some(written),
            b'\\' => {
                let escape = *rest.get(i)?;
                i += 1;
                let mut push = |bytes: &[u8], written: &mut usize| -> Option<()> {
                    if *written + bytes.len() > out.len() {
                        return None;
                    }
                    out[*written..*written + bytes.len()].copy_from_slice(bytes);
                    *written += bytes.len();
                    Some(())
                };
                match escape {
                    b'"' => push(b"\"", &mut written)?,
                    b'\\' => push(b"\\", &mut written)?,
                    b'/' => push(b"/", &mut written)?,
                    b'b' => push(&[0x08], &mut written)?,
                    b'f' => push(&[0x0c], &mut written)?,
                    b'n' => push(b"\n", &mut written)?,
                    b'r' => push(b"\r", &mut written)?,
                    b't' => push(b"\t", &mut written)?,
                    b'u' => {
                        let code = hex4(rest.get(i..i + 4)?)?;
                        i += 4;
                        // A surrogate pair, or a lone surrogate replaced.
                        let code = if (0xd800..0xdc00).contains(&code)
                            && rest.get(i..i + 2) == Some(b"\\u".as_slice())
                        {
                            match hex4(rest.get(i + 2..i + 6).unwrap_or(&[])) {
                                Some(low) if (0xdc00..0xe000).contains(&low) => {
                                    i += 6;
                                    0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00)
                                }
                                _ => 0xfffd,
                            }
                        } else if (0xd800..0xe000).contains(&code) {
                            0xfffd
                        } else {
                            code
                        };
                        let ch = char::from_u32(code)?;
                        let mut encoded = [0u8; 4];
                        push(ch.encode_utf8(&mut encoded).as_bytes(), &mut written)?;
                    }
                    _ => return None,
                }
            }
            _ => {
                if written >= out.len() {
                    return None;
                }
                out[written] = byte;
                written += 1;
            }
        }
    }
    None
}

fn hex4(bytes: &[u8]) -> Option<u32> {
    if bytes.len() != 4 {
        return None;
    }
    let mut total = 0u32;
    for byte in bytes {
        total = total * 16
            + match byte {
                b'0'..=b'9' => (byte - b'0') as u32,
                b'a'..=b'f' => (byte - b'a' + 10) as u32,
                b'A'..=b'F' => (byte - b'A' + 10) as u32,
                _ => return None,
            };
    }
    Some(total)
}

/// Builds the answer at the output offset.
struct Answer {
    len: usize,
}

impl Answer {
    fn new() -> Self {
        Self { len: 0 }
    }

    fn raw(&mut self, bytes: &[u8]) {
        let at = (OUTPUT + self.len) as *mut u8;
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), at, bytes.len()) };
        self.len += bytes.len();
    }

    /// A JSON string, escaped. Runs of ordinary bytes (a badge URL is
    /// mostly those) are copied in one go, not a call per byte.
    fn quoted(&mut self, bytes: &[u8]) {
        self.raw(b"\"");
        let mut run = 0;
        for (i, byte) in bytes.iter().enumerate() {
            let escape: &[u8] = match byte {
                b'"' => b"\\\"",
                b'\\' => b"\\\\",
                0x00..=0x1f => b"",
                _ => continue,
            };
            self.raw(&bytes[run..i]);
            if escape.is_empty() {
                let hex = b"0123456789abcdef";
                self.raw(&[
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    hex[(byte >> 4) as usize],
                    hex[(byte & 0xf) as usize],
                ]);
            } else {
                self.raw(escape);
            }
            run = i + 1;
        }
        self.raw(&bytes[run..]);
        self.raw(b"\"");
    }

    fn packed(&self) -> i64 {
        (((OUTPUT as u64) << 32) | self.len as u64) as i64
    }
}

/// `m:ss`, or `h:mm:ss` from an hour up: the built-in label's format.
fn elapsed_label(secs: u64, out: &mut [u8; 16]) -> usize {
    fn digits(out: &mut [u8; 16], len: &mut usize, mut n: u64, pad: bool) {
        let mut reversed = [0u8; 20];
        let mut count = 0;
        loop {
            reversed[count] = b'0' + (n % 10) as u8;
            count += 1;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        if pad && count == 1 {
            out[*len] = b'0';
            *len += 1;
        }
        while count > 0 {
            count -= 1;
            out[*len] = reversed[count];
            *len += 1;
        }
    }
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    let mut len = 0;
    if h > 0 {
        digits(out, &mut len, h, false);
        out[len] = b':';
        len += 1;
        digits(out, &mut len, m, true);
    } else {
        digits(out, &mut len, m, false);
    }
    out[len] = b':';
    len += 1;
    digits(out, &mut len, s, true);
    len
}

#[no_mangle]
pub extern "C" fn decorate_voice_participant(len: i32) -> i64 {
    let Some(request) = input(len) else {
        return 0;
    };
    let show_elapsed = boolean(request, b"\"show_elapsed\":", true);
    let show_tag = boolean(request, b"\"show_tag\":", true);
    let elapsed = number(request, b"\"elapsed_secs\":");

    // The worn tag and its badge, read before anything is written over the
    // output area. A tag the host would refuse (over 12 characters) is
    // left out instead of failing the whole answer.
    let mut tag = [0u8; 64];
    let mut tag_len = 0;
    let mut badge = [0u8; 512];
    let mut badge_len = 0;
    if show_tag {
        if let Some(tagged) = value(request, b"\"server_tag\":") {
            if !tagged.starts_with(b"null") {
                if let Some(rest) = value(tagged, b"\"tag\":") {
                    if let Some(read) = string(rest, &mut tag) {
                        let chars = tag[..read]
                            .iter()
                            .filter(|b| **b & 0xc0 != 0x80)
                            .count();
                        if read > 0 && chars <= 12 {
                            tag_len = read;
                        }
                    }
                }
                if tag_len > 0 {
                    if let Some(rest) = value(tagged, b"\"badge\":") {
                        badge_len = string(rest, &mut badge).unwrap_or(0);
                    }
                }
            }
        }
    }

    let mut answer = Answer::new();
    answer.raw(b"{\"chips\":[");
    if tag_len > 0 {
        answer.raw(b"{\"text\":");
        answer.quoted(&tag[..tag_len]);
        answer.raw(b",\"badge\":");
        if badge_len > 0 {
            answer.quoted(&badge[..badge_len]);
        } else {
            answer.raw(b"null");
        }
        answer.raw(b",\"tone\":\"neutral\",\"tooltip\":\"Server tag\"}");
    }
    answer.raw(b"],\"label\":");
    match (show_elapsed, elapsed) {
        (true, Some(secs)) => {
            let mut label = [0u8; 16];
            let label_len = elapsed_label(secs, &mut label);
            answer.quoted(&label[..label_len]);
        }
        _ => answer.raw(b"null"),
    }
    answer.raw(b",\"label_tone\":\"muted\"}");
    answer.packed()
}
