/// Linear-time O(n) SA-IS (Suffix Array Induced Sorting, Nong-Zhang-Chan 2009)
/// over an integer alphabet `0..alphabet_size`.
///
/// Precondition: `text` is non-empty, `text[text.len() - 1] == 0`,
/// and `text[i] > 0` for all `i < text.len() - 1`.
pub fn build_suffix_array(text: &[u32], alphabet_size: usize) -> Vec<u32> {
    let n = text.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![0];
    }
    if n == 2 {
        // text[1] == 0 < text[0]
        return vec![1, 0];
    }
    debug_assert_eq!(text[n - 1], 0, "SA-IS requires trailing sentinel 0");

    // 1. Classify suffixes into S-type (true) and L-type (false).
    let mut is_s = vec![false; n];
    is_s[n - 1] = true;
    for i in (0..n - 1).rev() {
        is_s[i] = if text[i] < text[i + 1] {
            true
        } else if text[i] > text[i + 1] {
            false
        } else {
            is_s[i + 1]
        };
    }

    #[inline]
    fn is_lms(is_s: &[bool], i: usize) -> bool {
        i > 0 && is_s[i] && !is_s[i - 1]
    }

    // 2. Bucket sizes.
    let mut counts = vec![0usize; alphabet_size];
    for &c in text {
        counts[c as usize] += 1;
    }

    // 3. Place LMS suffixes at bucket tails and run initial induced sort.
    const EMPTY: u32 = u32::MAX;
    let mut sa = vec![EMPTY; n];
    let mut tails = bucket_tails(&counts);
    for (i, &sym) in text.iter().enumerate().skip(1) {
        if is_lms(&is_s, i) {
            let c = sym as usize;
            tails[c] -= 1;
            sa[tails[c]] = i as u32;
        }
    }
    induce_sort(text, &mut sa, &is_s, &counts);

    // 4. Compact sorted LMS positions and assign lexicographical names.
    let mut lms_names = vec![EMPTY; n];
    let mut prev_lms: Option<usize> = None;
    let mut current_name: u32 = 0;

    for &pos_u32 in &sa {
        let pos = pos_u32 as usize;
        if is_lms(&is_s, pos) {
            if let Some(prev) = prev_lms {
                if !lms_equal(text, &is_s, prev, pos) {
                    current_name += 1;
                }
            }
            lms_names[pos] = current_name;
            prev_lms = Some(pos);
        }
    }

    let mut lms_positions = Vec::new();
    let mut reduced = Vec::new();
    for (i, &name) in lms_names.iter().enumerate().skip(1) {
        if name != EMPTY {
            lms_positions.push(i as u32);
            reduced.push(name);
        }
    }
    let m = reduced.len();
    let num_names = (current_name + 1) as usize;

    // 5. Sort LMS suffixes directly if names are unique, else recurse.
    let lms_sa = if num_names == m {
        let mut order = vec![0u32; m];
        for (idx, &name) in reduced.iter().enumerate() {
            order[name as usize] = idx as u32;
        }
        order
    } else {
        // Note: the last LMS position is always n-1 (sentinel 0), which uniquely gets name 0.
        build_suffix_array(&reduced, num_names)
    };

    // 6. Final induced sort placing sorted LMS suffixes at bucket tails.
    sa.fill(EMPTY);
    let mut tails = bucket_tails(&counts);
    for &rank_idx in lms_sa.iter().rev() {
        let pos = lms_positions[rank_idx as usize] as usize;
        let c = text[pos] as usize;
        tails[c] -= 1;
        sa[tails[c]] = pos as u32;
    }
    induce_sort(text, &mut sa, &is_s, &counts);

    sa
}

fn bucket_heads(counts: &[usize]) -> Vec<usize> {
    let mut heads = Vec::with_capacity(counts.len());
    let mut sum = 0usize;
    for &c in counts {
        heads.push(sum);
        sum += c;
    }
    heads
}

fn bucket_tails(counts: &[usize]) -> Vec<usize> {
    let mut tails = Vec::with_capacity(counts.len());
    let mut sum = 0usize;
    for &c in counts {
        sum += c;
        tails.push(sum);
    }
    tails
}

fn induce_sort(text: &[u32], sa: &mut [u32], is_s: &[bool], counts: &[usize]) {
    const EMPTY: u32 = u32::MAX;
    let n = text.len();

    // Left-to-right: induce L-type suffixes.
    let mut heads = bucket_heads(counts);
    for i in 0..n {
        let p = sa[i];
        if p != EMPTY && p > 0 {
            let prev = (p - 1) as usize;
            if !is_s[prev] {
                let c = text[prev] as usize;
                sa[heads[c]] = prev as u32;
                heads[c] += 1;
            }
        }
    }

    // Right-to-left: induce S-type suffixes.
    let mut tails = bucket_tails(counts);
    for i in (0..n).rev() {
        let p = sa[i];
        if p != EMPTY && p > 0 {
            let prev = (p - 1) as usize;
            if is_s[prev] {
                let c = text[prev] as usize;
                tails[c] -= 1;
                sa[tails[c]] = prev as u32;
            }
        }
    }
}

fn lms_equal(text: &[u32], is_s: &[bool], mut a: usize, mut b: usize) -> bool {
    let n = text.len();
    if a == b {
        return true;
    }
    let mut first = true;
    loop {
        if a == n - 1 || b == n - 1 {
            // Only equal if both hit the unique sentinel at the exact same position (impossible since a != b).
            return a == b;
        }
        if text[a] != text[b] || is_s[a] != is_s[b] {
            return false;
        }
        if !first {
            let a_lms = a > 0 && is_s[a] && !is_s[a - 1];
            let b_lms = b > 0 && is_s[b] && !is_s[b - 1];
            if a_lms || b_lms {
                return a_lms && b_lms;
            }
        }
        first = false;
        a += 1;
        b += 1;
    }
}

/// Linear-time Kasai LCP array construction:
/// `lcp[i]` = longest common prefix between `text[sa[i-1]..]` and `text[sa[i]..]` for `i >= 1`.
/// Stops comparisons at `stop_sym` (e.g. `DOC_SEP`) so matches never span across documents.
pub fn build_lcp_kasai(text: &[u32], sa: &[u32], stop_sym: u32) -> Vec<u32> {
    let n = text.len();
    if n == 0 {
        return Vec::new();
    }
    let mut rank = vec![0u32; n];
    for (i, &s) in sa.iter().enumerate() {
        rank[s as usize] = i as u32;
    }
    let mut lcp = vec![0u32; n];
    let mut k: usize = 0;
    for i in 0..n {
        let r = rank[i] as usize;
        if r == 0 {
            k = 0;
            continue;
        }
        let j = sa[r - 1] as usize;
        while i + k < n && j + k < n {
            let ca = text[i + k];
            let cb = text[j + k];
            if ca == cb && ca != stop_sym && ca != 0 {
                k += 1;
            } else {
                break;
            }
        }
        lcp[r] = k as u32;
        k = k.saturating_sub(1);
    }
    lcp
}
