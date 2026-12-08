//! Replaces secret values in a byte stream with `***`, also when one is split across reads.

const MASK: &[u8] = b"***";

pub struct Masker {
    /// Longest first.
    pats: Vec<Vec<u8>>,
    hold: Vec<u8>,
}

impl Masker {
    pub fn new(values: impl IntoIterator<Item = Vec<u8>>) -> Masker {
        let mut pats: Vec<Vec<u8>> = values.into_iter().filter(|v| !v.is_empty()).collect();
        pats.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        pats.dedup();
        Masker { pats, hold: vec![] }
    }

    /// Appends the masked text of what has been fed so far to `out`, holding back a tail that could still grow into a value.
    pub fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) {
        let mut buf = std::mem::take(&mut self.hold);
        buf.extend_from_slice(chunk);
        let mut i = 0;
        'scan: while i < buf.len() {
            let rest = &buf[i..];
            if self.pats.iter().any(|p| p.len() > rest.len() && p.starts_with(rest)) {
                break;
            }
            for p in &self.pats {
                if rest.starts_with(p) {
                    out.extend_from_slice(MASK);
                    i += p.len();
                    continue 'scan;
                }
            }
            out.push(buf[i]);
            i += 1;
        }
        self.hold = buf[i..].to_vec();
    }

    pub fn finish(&mut self, out: &mut Vec<u8>) {
        out.extend(std::mem::take(&mut self.hold));
    }
}

/// What to mask for a stored value: the value, it trimmed, and each line of a multi line one, since a key file may be printed in parts.
pub fn variants(value: &str) -> Vec<Vec<u8>> {
    let mut v = vec![value.as_bytes().to_vec(), value.trim().as_bytes().to_vec()];
    if value.trim().contains('\n') {
        v.extend(value.lines().map(str::trim).filter(|l| l.len() >= 8).map(|l| l.as_bytes().to_vec()));
    }
    v
}
