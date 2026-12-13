//! Sierra to CASM compilation with `pathfinder compile`, which reads a class
//! on stdin and writes its CASM to stdout. A node runs the same command for
//! every class it compiles.

use std::io::Write as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

use crate::run::Binary;

/// A class deployed on mainnet, and where its source is.
struct Class {
    /// GitHub repository, as `org/repo`.
    repo: &'static str,
    /// Tag or commit the class was built from, if known.
    revision: Option<&'static str>,
    class_hash: &'static str,
}

// TODO: Find the revisions of the AVNU, STRK and staking classes, e.g. by
// building candidate commits and comparing the class hash.
const CLASSES: [Class; 7] = [
    Class {
        repo: "OpenZeppelin/cairo-contracts",
        revision: Some("v1.0.0"),
        class_hash: "0x05b4b537eaa2399e3aa99c4e2e0208ebd6c71bc1467938cd52c798c601e43564",
    },
    Class {
        repo: "avnu-labs/avnu-contracts-v2",
        revision: None,
        class_hash: "0x0210cb6607c5d290d71584040936e0c429618c2d08765e5f7ccb71252595fb1b",
    },
    Class {
        repo: "starkware-libs/starkgate-contracts",
        revision: None,
        class_hash: "0x02e77ee61d4df3d988ee1f42ea5442e913862cc82c2584d212ecda76666498fc",
    },
    Class {
        repo: "EkuboProtocol/starknet-contracts",
        revision: Some("v5.0.3"),
        class_hash: "0x0423df19e032f2d9bf9bb5bc1ea96db2b06d4c752c8c130cba7d577eed1de20a",
    },
    Class {
        repo: "myBraavos/braavos-account-cairo",
        revision: Some("v1.0.0"),
        class_hash: "0x00816dd0297efc55dc1e7559020a3a825e81ef734b558f03c83325d4da7e6253",
    },
    Class {
        repo: "argentlabs/argent-contracts-starknet",
        revision: Some("account-0.4.0"),
        class_hash: "0x036078334509b514626504edc9fb252328d1a240e4e948bef8d0c08dff45927f",
    },
    Class {
        repo: "starkware-libs/starknet-staking",
        revision: None,
        class_hash: "0x05a93367d9e4fd00d9b17575cc52f70f8b48c3926da015cc7e87a3994f1c63a7",
    },
];
const FEEDER_GATEWAY_URL: &str = "https://feeder.alpha-mainnet.starknet.io/feeder_gateway";
/// Longest a class may take to download.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);
/// Unmeasured compilations of each class by each build. They also check
/// that every build compiles it.
pub const WARMUP_RUNS: usize = 2;
/// Measured compilations of each class by each build.
pub const MEASURED_RUNS: usize = 10;

/// The compilation results of a run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompileResults {
    pub classes: Vec<ClassResult>,
}

/// How long each build took to compile one class.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClassResult {
    /// GitHub repository, as `org/repo`.
    pub repo: String,
    /// Tag or commit the class was built from, if known.
    pub revision: Option<String>,
    pub class_hash: String,
    pub builds: Vec<CompileTimes>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompileTimes {
    pub label: String,
    /// Every measured compilation, in seconds.
    pub times_s: Vec<f64>,
}

pub fn run(binaries: &[Binary]) -> Result<CompileResults> {
    // All of them first, so that the measurements don't wait on the network.
    eprintln!("Downloading {} classes", CLASSES.len());
    let sierras = CLASSES
        .iter()
        .map(|class| {
            download(class.class_hash).with_context(|| format!("downloading {}", class.repo))
        })
        .collect::<Result<Vec<_>>>()?;
    let classes = CLASSES
        .iter()
        .zip(&sierras)
        .map(|(class, sierra)| measure(binaries, class, sierra))
        .collect::<Result<_>>()?;
    Ok(CompileResults { classes })
}

fn measure(binaries: &[Binary], class: &Class, sierra: &[u8]) -> Result<ClassResult> {
    let name = class.repo;
    eprintln!("Compiling {name}");
    let compile = |binary: &Binary| {
        compile(binary, sierra).with_context(|| format!("{} compiling {name}", binary.label))
    };
    for binary in binaries {
        for _ in 0..WARMUP_RUNS {
            compile(binary)?;
        }
    }
    let mut times = vec![Vec::with_capacity(MEASURED_RUNS); binaries.len()];
    for round in 0..MEASURED_RUNS {
        // Alternate the order, so that drift affects every build alike.
        let order: Vec<usize> = match round % 2 {
            0 => (0..binaries.len()).collect(),
            _ => (0..binaries.len()).rev().collect(),
        };
        for i in order {
            times[i].push(compile(&binaries[i])?);
        }
    }
    Ok(ClassResult {
        repo: class.repo.into(),
        revision: class.revision.map(Into::into),
        class_hash: class.class_hash.into(),
        builds: binaries
            .iter()
            .zip(times)
            .map(|(binary, times_s)| CompileTimes {
                label: binary.label.clone(),
                times_s,
            })
            .collect(),
    })
}

/// Compile `sierra` once and return how long it took, in seconds.
fn compile(binary: &Binary, sierra: &[u8]) -> Result<f64> {
    let started = Instant::now();
    let mut child = Command::new(&binary.path)
        .arg("compile")
        .stdin(Stdio::piped())
        // The CASM isn't needed, and reading it would add to the time.
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("running {}", binary.path.display()))?;
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(sierra)?;
    let output = child.wait_with_output()?;
    let time = started.elapsed().as_secs_f64();
    ensure!(
        output.status.success(),
        "{}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(time)
}

fn download(class_hash: &str) -> Result<Vec<u8>> {
    let url = format!("{FEEDER_GATEWAY_URL}/get_class_by_hash?classHash={class_hash}");
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(DOWNLOAD_TIMEOUT))
        .build()
        .into();
    Ok(agent.get(&url).call()?.body_mut().read_to_vec()?)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    use super::*;

    /// A stand-in for `pathfinder compile` that runs `script`.
    fn binary(dir: &Path, label: &str, script: &str) -> Binary {
        let path = dir.join(label);
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        Binary {
            label: label.into(),
            path,
        }
    }

    #[test]
    fn measures_every_build() {
        let dir = tempfile::tempdir().unwrap();
        let compiles = "cat > /dev/null; echo '{}'";
        let binaries = [
            binary(dir.path(), "a", compiles),
            binary(dir.path(), "b", compiles),
        ];
        let result = measure(&binaries, &CLASSES[0], b"{}").unwrap();
        assert_eq!(result.builds.len(), 2);
        assert!(result
            .builds
            .iter()
            .all(|build| build.times_s.len() == MEASURED_RUNS));
    }
}
