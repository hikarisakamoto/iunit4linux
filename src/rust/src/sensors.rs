//! Finding CPU and GPU temperature inputs under `/sys/class/hwmon`, and reading them.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use crate::sysfs::{natural_cmp, read_attr};

pub const HWMON_ROOT: &str = "/sys/class/hwmon";

#[derive(Debug)]
struct Sensor {
    path: PathBuf,
    label: Option<String>, // many drivers expose no label at all
}

/// Degrees Celsius from a hwmon `temp*_input` file, which holds millidegrees.
pub fn read_temp(path: &Path) -> Result<f64, Box<dyn Error>> {
    let text = read_attr(path)?;
    let milli: i32 = text
        .parse()
        .map_err(|e| format!("parse {}: {e} ({text:?})", path.display()))?;
    Ok(f64::from(milli) / 1000.0)
}

/// CPU package temperature: AMD `k10temp` Tctl, else Intel `coretemp` package.
pub fn find_cpu(root: &Path) -> Option<PathBuf> {
    find_sensor(root, "k10temp", &["Tctl"], Instance::First)
        .or_else(|| find_sensor(root, "coretemp", &["Package id 0"], Instance::First))
}

/// AMD GPU edge temperature, from the discrete card if there is also an iGPU.
pub fn find_gpu(root: &Path) -> Option<PathBuf> {
    find_sensor(root, "amdgpu", &["edge"], Instance::MostInputs)
}

/// Which hwmon directory to use when several belong to one driver.
#[derive(Clone, Copy)]
enum Instance {
    /// The lowest-numbered one. Right for CPUs: coretemp has one directory per
    /// socket, and "Package id 0" lives in the first.
    First,
    /// The one with the most temperature inputs. Tells a discrete GPU (edge,
    /// junction, mem) from an iGPU (edge only) when both bind amdgpu. A tie goes
    /// to the lowest-numbered.
    MostInputs,
}

/// Picks a temperature input for `driver`: within the chosen directory, the
/// first label in `preferred` that exists, else the lowest-numbered input.
fn find_sensor(root: &Path, driver: &str, preferred: &[&str], pick: Instance) -> Option<PathBuf> {
    let mut best: Vec<Sensor> = Vec::new();
    for dir in hwmon_by_driver(root, driver) {
        let inputs = temp_inputs(&dir);
        if inputs.len() > best.len() {
            best = inputs;
            if let Instance::First = pick {
                break;
            }
        }
    }

    for want in preferred {
        let labelled = best.iter().find(|s| {
            s.label
                .as_deref()
                .is_some_and(|l| l.eq_ignore_ascii_case(want))
        });
        if let Some(s) = labelled {
            return Some(s.path.clone());
        }
    }
    best.into_iter().next().map(|s| s.path)
}

/// Every hwmon directory whose `name` is `driver`, lowest number first.
///
/// Entries under /sys/class/hwmon are symlinks, so `DirEntry::file_type()`
/// would call every one of them "not a directory". Reading `name` is the test.
fn hwmon_by_driver(root: &Path, driver: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter(|e| read_attr(&e.path().join("name")).is_ok_and(|n| n == driver))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect();
    dirs.sort_by(|a, b| natural_cmp(&a.0, &b.0));
    dirs.into_iter().map(|(_, path)| path).collect()
}

/// Every `temp<N>_input` in one hwmon directory with its label, by N.
/// Enumerates rather than counting: k10temp has temp1, temp3 and temp4.
fn temp_inputs(dir: &Path) -> Vec<Sensor> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(u32, Sensor)> = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some((digits, index)) = file_name.to_str().and_then(temp_index) else {
            continue;
        };
        let label = read_attr(&dir.join(format!("temp{digits}_label"))).ok();
        found.push((
            index,
            Sensor {
                path: entry.path(),
                label,
            },
        ));
    }
    found.sort_by_key(|(index, _)| *index);
    found.into_iter().map(|(_, sensor)| sensor).collect()
}

/// `"temp3_input"` -> `("3", 3)`. Anything else, including `temp1_crit`, is `None`.
fn temp_index(file_name: &str) -> Option<(&str, u32)> {
    let digits = file_name.strip_prefix("temp")?.strip_suffix("_input")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((digits, digits.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempTree;

    /// Lays out a hwmon device the way the kernel does: the class entry is a
    /// symlink to a directory elsewhere, holding `name` and the temp files.
    fn hwmon(t: &TempTree, entry: &str, driver: &str, temps: &[(u32, Option<&str>)]) {
        let dev = format!("devices/{entry}");
        t.write(&format!("{dev}/name"), &format!("{driver}\n"));
        for &(n, label) in temps {
            t.write(&format!("{dev}/temp{n}_input"), "45000\n");
            t.write(&format!("{dev}/temp{n}_crit"), "100000\n");
            if let Some(label) = label {
                t.write(&format!("{dev}/temp{n}_label"), &format!("{label}\n"));
            }
        }
        t.symlink(&format!("class/{entry}"), &dev);
    }

    fn found(t: &TempTree, p: Option<PathBuf>) -> Option<String> {
        p.map(|p| {
            p.strip_prefix(t.path("class"))
                .unwrap()
                .display()
                .to_string()
        })
    }

    #[test]
    fn k10temp_tctl_despite_hole_in_numbering() {
        let t = TempTree::new();
        hwmon(&t, "hwmon0", "nvme", &[(1, Some("Composite"))]);
        hwmon(
            &t,
            "hwmon6",
            "k10temp",
            &[(1, Some("Tctl")), (3, Some("Tccd1")), (4, Some("Tccd2"))],
        );
        assert_eq!(
            found(&t, find_cpu(&t.path("class"))).as_deref(),
            Some("hwmon6/temp1_input")
        );
    }

    #[test]
    fn preferred_label_beats_lower_numbered_input() {
        let t = TempTree::new();
        hwmon(
            &t,
            "hwmon3",
            "coretemp",
            &[
                (1, Some("Core 0")),
                (2, Some("Package id 0")),
                (3, Some("Core 1")),
            ],
        );
        assert_eq!(
            found(&t, find_cpu(&t.path("class"))).as_deref(),
            Some("hwmon3/temp2_input")
        );
    }

    #[test]
    fn cpu_uses_first_socket_even_if_another_has_more_inputs() {
        // Package 0 has a core offline, so its directory has fewer inputs.
        let t = TempTree::new();
        hwmon(
            &t,
            "hwmon2",
            "coretemp",
            &[(1, Some("Package id 0")), (2, Some("Core 0"))],
        );
        hwmon(
            &t,
            "hwmon3",
            "coretemp",
            &[
                (1, Some("Package id 1")),
                (2, Some("Core 0")),
                (3, Some("Core 1")),
            ],
        );
        assert_eq!(
            found(&t, find_cpu(&t.path("class"))).as_deref(),
            Some("hwmon2/temp1_input")
        );
    }

    #[test]
    fn cpu_skips_a_first_directory_with_no_inputs() {
        let t = TempTree::new();
        hwmon(&t, "hwmon2", "coretemp", &[]);
        hwmon(&t, "hwmon3", "coretemp", &[(1, Some("Package id 0"))]);
        assert_eq!(
            found(&t, find_cpu(&t.path("class"))).as_deref(),
            Some("hwmon3/temp1_input")
        );
    }

    #[test]
    fn discrete_gpu_beats_igpu_by_sensor_count() {
        let t = TempTree::new();
        hwmon(&t, "hwmon2", "amdgpu", &[(1, Some("edge"))]);
        hwmon(
            &t,
            "hwmon10",
            "amdgpu",
            &[(1, Some("edge")), (2, Some("junction")), (3, Some("mem"))],
        );
        assert_eq!(
            found(&t, find_gpu(&t.path("class"))).as_deref(),
            Some("hwmon10/temp1_input")
        );
    }

    #[test]
    fn tie_goes_to_lowest_number_not_lexical_first() {
        let t = TempTree::new();
        hwmon(&t, "hwmon10", "amdgpu", &[(1, Some("edge"))]);
        hwmon(&t, "hwmon2", "amdgpu", &[(1, Some("edge"))]);
        assert_eq!(
            found(&t, find_gpu(&t.path("class"))).as_deref(),
            Some("hwmon2/temp1_input")
        );
    }

    #[test]
    fn unlabelled_falls_back_to_lowest_input() {
        let t = TempTree::new();
        hwmon(&t, "hwmon1", "amdgpu", &[(10, None), (2, None)]);
        assert_eq!(
            found(&t, find_gpu(&t.path("class"))).as_deref(),
            Some("hwmon1/temp2_input")
        );
    }

    #[test]
    fn absent_driver_or_root_is_none() {
        let t = TempTree::new();
        hwmon(&t, "hwmon0", "nvme", &[(1, Some("Composite"))]);
        hwmon(&t, "hwmon1", "amdgpu", &[]);
        assert_eq!(find_cpu(&t.path("class")), None);
        assert_eq!(find_gpu(&t.path("class")), None);
        assert_eq!(find_gpu(&t.path("does-not-exist")), None);
    }

    #[test]
    fn temp_index_is_strict() {
        assert_eq!(temp_index("temp1_input"), Some(("1", 1)));
        assert_eq!(temp_index("temp12_input"), Some(("12", 12)));
        for name in [
            "temp_input",
            "tempX_input",
            "temp1_crit",
            "temp1_input~",
            "in0_input",
            "temp+1_input",
        ] {
            assert_eq!(temp_index(name), None, "{name}");
        }
    }

    #[test]
    fn read_temp_converts_millidegrees() {
        let t = TempTree::new();
        t.write("a", "47125\n");
        t.write("b", "-1500\n");
        t.write("c", "k10temp\n");
        assert_eq!(read_temp(&t.path("a")).unwrap(), 47.125);
        assert_eq!(read_temp(&t.path("b")).unwrap(), -1.5);
        let err = read_temp(&t.path("c")).unwrap_err().to_string();
        assert!(
            err.starts_with("parse ") && err.contains("k10temp"),
            "{err}"
        );
        let err = read_temp(&t.path("missing")).unwrap_err().to_string();
        assert!(err.starts_with("read ") && err.contains("missing"), "{err}");
    }
}
