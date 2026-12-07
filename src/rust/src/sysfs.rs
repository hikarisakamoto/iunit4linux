//! Reading sysfs attributes, and ordering sysfs entries the way people number them.

use std::cmp::Ordering;
use std::error::Error;
use std::fs::File;
use std::io::Read;
use std::path::Path;

/// sysfs attributes are at most one page. The cap also keeps a mistaken
/// override such as `ANTEC_CPU_SENSOR=/dev/zero` from reading forever.
const MAX_ATTR_LEN: u64 = 4096;

/// Reads a small sysfs file and trims the trailing newline. Errors name the path.
pub fn read_attr(path: &Path) -> Result<String, Box<dyn Error>> {
    let mut text = String::new();
    File::open(path)
        .and_then(|f| f.take(MAX_ATTR_LEN).read_to_string(&mut text))
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    Ok(text.trim().to_owned())
}

/// Orders names like `hwmon2` before `hwmon10`, which a plain string sort
/// gets backwards. Names that do not end in a number sort as text.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (a_stem, a_num) = split_trailing_number(a);
    let (b_stem, b_num) = split_trailing_number(b);
    a_stem.cmp(b_stem).then(a_num.cmp(&b_num)).then(a.cmp(b))
}

fn split_trailing_number(s: &str) -> (&str, Option<u64>) {
    let stem = s.trim_end_matches(|c: char| c.is_ascii_digit());
    (stem, s[stem.len()..].parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempTree;

    #[test]
    fn natural_order() {
        let mut names = vec!["hwmon10", "hwmon2", "hwmon1", "hidraw0", "hwmon"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["hidraw0", "hwmon", "hwmon1", "hwmon2", "hwmon10"]);
    }

    #[test]
    fn read_attr_trims_and_names_path_on_error() {
        let t = TempTree::new();
        t.write("name", "k10temp\n");
        assert_eq!(read_attr(&t.path("name")).unwrap(), "k10temp");

        let err = read_attr(&t.path("missing")).unwrap_err().to_string();
        assert!(err.contains("missing"), "{err}");
    }

    #[test]
    fn read_attr_is_bounded() {
        let t = TempTree::new();
        t.write("big", &"1".repeat(10_000));
        assert_eq!(
            read_attr(&t.path("big")).unwrap().len(),
            MAX_ATTR_LEN as usize
        );
    }
}
