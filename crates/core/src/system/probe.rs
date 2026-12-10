//! The facts about the machine that take a helper process or a `/proc` read
//! to learn. They are gathered at most once a day (see the cache in the
//! parent module), each helper with a timeout, so a hanging `system_profiler`
//! can no longer hang the CLI as it did in 3.x.

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use std::time::Duration;

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use gpterminal_exec::Program;

/// What a probe found. An empty string or `None` means "could not tell".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Hardware {
    pub os: String,
    pub cpu: String,
    pub memory_bytes: Option<u64>,
    pub gpu: String,
    /// Only where the environment does not carry it (Windows).
    pub locale: Option<String>,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn run(program: &str, args: &[&str], limit: Duration) -> Option<String> {
    let output = Program::new(program)
        .args(args)
        .timeout(limit)
        .max_output(256 * 1024)
        .output_blocking()
        .ok()?;
    output.success().then(|| output.stdout_text())
}

#[cfg(target_os = "macos")]
pub(super) fn probe() -> Hardware {
    const LIMIT: Duration = Duration::from_secs(5);
    // system_profiler alone takes up to a second on a cold cache; the three
    // helpers run side by side.
    let (version, sysctl, displays) = std::thread::scope(|scope| {
        let version = scope.spawn(|| run("sw_vers", &[], LIMIT));
        let sysctl = scope.spawn(|| {
            run(
                "sysctl",
                &["-n", "machdep.cpu.brand_string", "hw.memsize"],
                LIMIT,
            )
        });
        let displays = scope.spawn(|| run("system_profiler", &["SPDisplaysDataType"], LIMIT));
        (
            version.join().ok().flatten(),
            sysctl.join().ok().flatten(),
            displays.join().ok().flatten(),
        )
    });
    let (cpu, memory_bytes) = sysctl.as_deref().map(macos_sysctl).unwrap_or_default();
    Hardware {
        os: version
            .as_deref()
            .and_then(macos_version)
            .unwrap_or_else(|| "macOS".to_string()),
        cpu,
        memory_bytes,
        gpu: displays.as_deref().and_then(macos_gpu).unwrap_or_default(),
        locale: None,
    }
}

/// `macOS 26.3` from the `ProductName:` and `ProductVersion:` lines.
#[cfg(any(target_os = "macos", test))]
fn macos_version(sw_vers: &str) -> Option<String> {
    let field = |name: &str| {
        sw_vers
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let name = field("ProductName:")?;
    Some(match field("ProductVersion:") {
        Some(version) => format!("{name} {version}"),
        None => name,
    })
}

/// The two lines `sysctl -n machdep.cpu.brand_string hw.memsize` prints.
#[cfg(any(target_os = "macos", test))]
fn macos_sysctl(output: &str) -> (String, Option<u64>) {
    let mut lines = output.lines().map(str::trim);
    let cpu = lines.next().unwrap_or_default().to_string();
    let memory = lines.next().and_then(|bytes| bytes.parse().ok());
    (cpu, memory)
}

#[cfg(any(target_os = "macos", test))]
fn macos_gpu(system_profiler: &str) -> Option<String> {
    system_profiler
        .lines()
        .find_map(|line| line.trim().strip_prefix("Chipset Model:"))
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(target_os = "linux")]
pub(super) fn probe() -> Hardware {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    let release = read("/etc/os-release").or_else(|| read("/usr/lib/os-release"));
    let kernel = read("/proc/sys/kernel/osrelease");
    Hardware {
        os: linux_os(release.as_deref(), kernel.as_deref()),
        cpu: read("/proc/cpuinfo")
            .as_deref()
            .and_then(linux_cpu)
            .unwrap_or_default(),
        memory_bytes: read("/proc/meminfo").as_deref().and_then(linux_memory),
        gpu: run("lspci", &[], Duration::from_secs(3))
            .as_deref()
            .and_then(linux_gpu)
            .unwrap_or_default(),
        locale: None,
    }
}

/// `Ubuntu 24.04.1 LTS (Linux 6.8.0-45-generic)`. The distribution comes
/// from os-release (`PRETTY_NAME`, else `NAME` and `VERSION`), with either
/// kind of quote removed; 3.x left single quotes in.
#[cfg(any(target_os = "linux", test))]
fn linux_os(os_release: Option<&str>, kernel: Option<&str>) -> String {
    let field = |name: &str| {
        os_release?
            .lines()
            .find_map(|line| line.trim().strip_prefix(name)?.strip_prefix('='))
            .map(|value| value.trim().trim_matches(['"', '\'']).to_string())
            .filter(|value| !value.is_empty())
    };
    let distribution = field("PRETTY_NAME").or_else(|| {
        let name = field("NAME")?;
        Some(match field("VERSION") {
            Some(version) => format!("{name} {version}"),
            None => name,
        })
    });
    let kernel = kernel.map(str::trim).filter(|k| !k.is_empty());
    match (distribution, kernel) {
        (Some(distribution), Some(kernel)) => format!("{distribution} (Linux {kernel})"),
        (Some(distribution), None) => distribution,
        (None, Some(kernel)) => format!("Linux {kernel}"),
        (None, None) => "Linux".to_string(),
    }
}

/// The processor's name. x86 has `model name`; ARM boards have `Model` or
/// `Hardware` instead, which 3.x did not look at and so reported `unknown`.
#[cfg(any(target_os = "linux", test))]
fn linux_cpu(cpuinfo: &str) -> Option<String> {
    ["model name", "Model", "Hardware", "cpu model", "cpu"]
        .iter()
        .find_map(|wanted| {
            cpuinfo.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                (key.trim() == *wanted && !value.trim().is_empty())
                    .then(|| value.trim().to_string())
            })
        })
}

/// `MemTotal:       16384256 kB` in bytes.
#[cfg(any(target_os = "linux", test))]
fn linux_memory(meminfo: &str) -> Option<u64> {
    let value = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let kilobytes: u64 = value.trim().trim_end_matches("kB").trim().parse().ok()?;
    kilobytes.checked_mul(1024)
}

/// The first display adapter `lspci` lists. Laptops with a second GPU and
/// headless accelerators appear as `3D controller` or `Display controller`,
/// not `VGA`.
#[cfg(any(target_os = "linux", test))]
fn linux_gpu(lspci: &str) -> Option<String> {
    lspci.lines().find_map(|line| {
        let lower = line.to_ascii_lowercase();
        let is_display = [
            "vga compatible controller",
            "3d controller",
            "display controller",
        ]
        .iter()
        .any(|class| lower.contains(class));
        let (_, name) = line.split_once(": ")?;
        is_display.then(|| name.trim().to_string())
    })
}

/// One PowerShell process asking CIM for everything: `wmic`, which 3.x ran
/// five times, is no longer installed on current Windows.
#[cfg(windows)]
pub(super) fn probe() -> Hardware {
    const SCRIPT: &str = "$os = Get-CimInstance Win32_OperatingSystem; \
        $cpu = Get-CimInstance Win32_Processor | Select-Object -First 1; \
        $gpu = Get-CimInstance Win32_VideoController | Select-Object -First 1; \
        \"os=$($os.Caption) $($os.Version)\"; \
        \"memory_kb=$($os.TotalVisibleMemorySize)\"; \
        \"cpu=$($cpu.Name)\"; \
        \"gpu=$($gpu.Name)\"; \
        \"locale=$((Get-Culture).Name)\"";
    let args = [
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        SCRIPT,
    ];
    let limit = Duration::from_secs(10);
    ["powershell", "pwsh"]
        .iter()
        .find_map(|shell| run(shell, &args, limit))
        .map(|facts| windows_facts(&facts))
        .unwrap_or_else(|| Hardware {
            os: "Windows".to_string(),
            ..Hardware::default()
        })
}

/// The `key=value` lines the CIM script prints.
#[cfg(any(windows, test))]
fn windows_facts(output: &str) -> Hardware {
    let field = |name: &str| {
        output
            .lines()
            .find_map(|line| line.trim().strip_prefix(name)?.strip_prefix('='))
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    Hardware {
        os: field("os").unwrap_or_else(|| "Windows".to_string()),
        cpu: field("cpu").unwrap_or_default(),
        memory_bytes: field("memory_kb")
            .and_then(|kb| kb.parse::<u64>().ok())
            .and_then(|kb| kb.checked_mul(1024)),
        gpu: field("gpu").unwrap_or_default(),
        locale: field("locale"),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub(super) fn probe() -> Hardware {
    Hardware {
        os: std::env::consts::OS.to_string(),
        ..Hardware::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_facts_are_read_from_helper_output() {
        let sw_vers = "ProductName:\t\tmacOS\nProductVersion:\t\t26.3\nBuildVersion:\t\t25D125\n";
        assert_eq!(macos_version(sw_vers).as_deref(), Some("macOS 26.3"));
        assert_eq!(
            macos_version("ProductName:\tmacOS\n").as_deref(),
            Some("macOS")
        );
        assert_eq!(macos_version("nonsense"), None);

        assert_eq!(
            macos_sysctl("Apple M4 Pro\n51539607552\n"),
            ("Apple M4 Pro".to_string(), Some(51_539_607_552))
        );
        assert_eq!(macos_sysctl(""), (String::new(), None));

        let profiler = "Graphics/Displays:\n\n    Apple M4 Pro:\n\n      Chipset Model: Apple M4 Pro\n      Type: GPU\n";
        assert_eq!(macos_gpu(profiler).as_deref(), Some("Apple M4 Pro"));
        assert_eq!(macos_gpu("Graphics/Displays:\n"), None);
    }

    #[test]
    fn linux_names_the_distribution_and_the_kernel() {
        let ubuntu = "NAME=\"Ubuntu\"\nVERSION=\"24.04.1 LTS (Noble Numbat)\"\nPRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\n";
        assert_eq!(
            linux_os(Some(ubuntu), Some("6.8.0-45-generic\n")),
            "Ubuntu 24.04.1 LTS (Linux 6.8.0-45-generic)"
        );
        // Single quotes are legal in os-release; 3.x kept them.
        assert_eq!(
            linux_os(Some("PRETTY_NAME='Alpine Linux v3.20'\n"), None),
            "Alpine Linux v3.20"
        );
        assert_eq!(
            linux_os(Some("NAME=Arch\nVERSION=rolling\n"), None),
            "Arch rolling"
        );
        assert_eq!(linux_os(Some("NAME=Void\n"), None), "Void");
        assert_eq!(linux_os(None, Some("6.1.0")), "Linux 6.1.0");
        assert_eq!(linux_os(None, None), "Linux");
    }

    #[test]
    fn linux_finds_a_cpu_name_on_arm_too() {
        let x86 = "processor\t: 0\nvendor_id\t: GenuineIntel\nmodel name\t: Intel(R) Core(TM) i7-1185G7\n";
        assert_eq!(
            linux_cpu(x86).as_deref(),
            Some("Intel(R) Core(TM) i7-1185G7")
        );
        // 3.x reported `unknown` here.
        let pi = "processor\t: 0\nBogoMIPS\t: 108.00\nCPU implementer\t: 0x41\n\nHardware\t: BCM2835\nModel\t\t: Raspberry Pi 4 Model B Rev 1.4\n";
        assert_eq!(
            linux_cpu(pi).as_deref(),
            Some("Raspberry Pi 4 Model B Rev 1.4")
        );
        assert_eq!(linux_cpu("processor\t: 0\n"), None);
    }

    #[test]
    fn linux_memory_is_converted_to_bytes() {
        let meminfo = "MemTotal:       16384256 kB\nMemFree:         1234 kB\n";
        assert_eq!(linux_memory(meminfo), Some(16_384_256 * 1024));
        assert_eq!(linux_memory("MemFree: 1 kB\n"), None);
        assert_eq!(linux_memory("MemTotal: lots\n"), None);
    }

    #[test]
    fn linux_sees_display_adapters_that_are_not_vga() {
        let vga = "00:02.0 VGA compatible controller: Intel Corporation TigerLake-LP GT2 [Iris Xe Graphics] (rev 01)\n";
        assert_eq!(
            linux_gpu(vga).as_deref(),
            Some("Intel Corporation TigerLake-LP GT2 [Iris Xe Graphics] (rev 01)")
        );
        // 3.x only considered lines containing `vga`.
        let nvidia = "00:1f.3 Audio device: Intel Corporation Device\n01:00.0 3D controller: NVIDIA Corporation GA107M [GeForce RTX 3050]\n";
        assert_eq!(
            linux_gpu(nvidia).as_deref(),
            Some("NVIDIA Corporation GA107M [GeForce RTX 3050]")
        );
        assert_eq!(linux_gpu("00:1f.3 Audio device: Intel\n"), None);
    }

    #[test]
    fn windows_facts_come_from_the_cim_lines() {
        let output = "os=Microsoft Windows 11 Pro 10.0.26100\r\nmemory_kb=33400000\r\ncpu=AMD Ryzen 7 7840U w/ Radeon 780M Graphics\r\ngpu=AMD Radeon 780M Graphics\r\nlocale=fr-FR\r\n";
        assert_eq!(
            windows_facts(output),
            Hardware {
                os: "Microsoft Windows 11 Pro 10.0.26100".to_string(),
                cpu: "AMD Ryzen 7 7840U w/ Radeon 780M Graphics".to_string(),
                memory_bytes: Some(33_400_000 * 1024),
                gpu: "AMD Radeon 780M Graphics".to_string(),
                locale: Some("fr-FR".to_string()),
            }
        );
        let bare = windows_facts("os=\r\ngpu=\r\n");
        assert_eq!(bare.os, "Windows");
        assert_eq!(bare.memory_bytes, None);
        assert_eq!(bare.locale, None);
    }
}
