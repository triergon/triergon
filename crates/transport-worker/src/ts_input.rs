//! Shared arguments and charged preloading for MPEG-TS worker modes.

use crate::runner::{MAX_INPUT, Result};
use std::io::Read;
use std::path::{Path, PathBuf};
use triergon_core::{Budget, BudgetVec, Bytes, Error, SourceCapabilities, SourceId};
use triergon_mpegts::compat::dts::UnlabelledCore;
use triergon_mpegts::compat::pes::PcrPolicy;
use triergon_mpegts::psi::DescriptorNamespace;
use triergon_mpegts::{PacketFormat, ReaderConfig};

/// Bound the preloaded entity list independently of the byte budget.
const MAX_ENTITIES: usize = 64;
pub(crate) const FIRST_SOURCE: SourceId = SourceId(1);

pub(crate) struct Entity {
    pub(crate) source: SourceId,
    pub(crate) input: Bytes,
    pub(crate) discontinuity: bool,
    position_base: u64,
}

pub(crate) fn capabilities(input: &Bytes) -> SourceCapabilities {
    SourceCapabilities {
        length: Some(input.len() as u64),
        random_access: false,
    }
}

/// A preloaded sequence of actual media entities, all charged to one pool.
pub(crate) struct Request {
    pub(crate) format: PacketFormat,
    pub(crate) program: u16,
    pub(crate) namespace: DescriptorNamespace,
    pub(crate) unlabelled_dts_core: Option<UnlabelledCore>,
    pub(crate) probe_dts_core: bool,
    pub(crate) pcr_policy: PcrPolicy,
    /// The first physical entity, with source ID 1.
    pub(crate) input: Bytes,
    pub(crate) following: BudgetVec<Entity>,
}

impl Request {
    #[cfg(test)]
    pub(crate) fn single_ts188(pool: &Budget, input: &[u8]) -> Self {
        Self {
            format: PacketFormat::Ts188,
            program: 1,
            namespace: DescriptorNamespace::Unspecified,
            unlabelled_dts_core: None,
            probe_dts_core: false,
            pcr_policy: PcrPolicy::Strict,
            input: Bytes::copy_from_slice(pool, input).unwrap(),
            following: BudgetVec::new(pool),
        }
    }

    /// The default reader settings for the selected program.
    pub(crate) fn reader_config(&self) -> ReaderConfig {
        ReaderConfig {
            format: self.format,
            program: Some(self.program),
            descriptor_namespace: self.namespace,
            ..ReaderConfig::default()
        }
    }

    pub(crate) fn position_base(&self, source: SourceId) -> Option<u64> {
        if source == FIRST_SOURCE {
            return Some(0);
        }
        let index = usize::try_from(source.0.checked_sub(2)?).ok()?;
        self.following
            .as_slice()
            .get(index)
            .map(|entity| entity.position_base)
    }
}

pub(crate) fn parse_access_units(
    pool: &Budget,
    path: &Path,
    arguments: &[String],
) -> Result<Request> {
    let (pcr_policy, arguments) = match arguments.split_last() {
        Some((last, rest)) if last == "--ignore-pcr-reserved-bits" => {
            (PcrPolicy::IgnoreReservedBits, rest)
        }
        _ => (PcrPolicy::Strict, arguments),
    };
    let mut request = parse_access_unit_selection(pool, path, arguments)?;
    request.pcr_policy = pcr_policy;
    Ok(request)
}

fn parse_access_unit_selection(
    pool: &Budget,
    path: &Path,
    arguments: &[String],
) -> Result<Request> {
    if let Some((last, rest)) = arguments.split_last()
        && last == "--probe-dts-core"
    {
        if !matches!(rest, [size, _] if size == "188") {
            return Err("--probe-dts-core requires one TS188 entity and no namespace".into());
        }
        let mut request = parse(pool, path, rest)?;
        request.probe_dts_core = true;
        return Ok(request);
    }
    let Some((pid, rest)) = arguments
        .split_last()
        .and_then(|(last, rest)| last.strip_prefix("--dts-core=").map(|pid| (pid, rest)))
    else {
        return parse(pool, path, arguments);
    };
    let pid = pid.parse()?;
    let single_entity = match rest {
        [_, _] => true,
        [_, _, namespace] => namespace == "--dvb" || namespace == "--atsc",
        _ => false,
    };
    if !single_entity {
        return Err("--dts-core requires one physical entity".into());
    }
    let mut request = parse(pool, path, rest)?;
    request.unlabelled_dts_core = Some(UnlabelledCore {
        program: request.program,
        pid,
    });
    Ok(request)
}

pub(crate) fn parse(pool: &Budget, path: &Path, arguments: &[String]) -> Result<Request> {
    let usage = "expected SIZE PROGRAM [--dvb|--atsc] [[--discontinuity] ENTITY]...";
    let [size, program, rest @ ..] = arguments else {
        return Err(usage.into());
    };
    let format = match size.as_str() {
        "188" => PacketFormat::Ts188,
        "192" => PacketFormat::M2ts192,
        _ => return Err(usage.into()),
    };
    let program: u16 = program.parse()?;
    let (namespace, rest) = match rest {
        [option, rest @ ..] if option == "--dvb" => (DescriptorNamespace::Dvb, rest),
        [option, rest @ ..] if option == "--atsc" => (DescriptorNamespace::Atsc, rest),
        _ => (DescriptorNamespace::Unspecified, rest),
    };
    let input = load_entity(pool, path, MAX_INPUT)?;
    let mut remaining = MAX_INPUT - input.len() as u64;
    let mut following = BudgetVec::new(pool);
    let mut rest = rest.iter();
    while let Some(argument) = rest.next() {
        if following.len() == MAX_ENTITIES - 1 {
            return Err(Error::Policy("TS media entity count").into());
        }
        let discontinuity = argument == "--discontinuity";
        let name = if discontinuity {
            rest.next().ok_or(usage)?
        } else {
            argument
        };
        let position_base = MAX_INPUT - remaining;
        let bytes = load_entity(pool, &entity(path, name)?, remaining)?;
        remaining -= bytes.len() as u64;
        let source = SourceId(2 + following.len() as u64);
        following
            .try_push(Entity {
                source,
                input: bytes,
                discontinuity,
                position_base,
            })
            .map_err(|error| error.error)?;
    }
    Ok(Request {
        format,
        program,
        namespace,
        unlabelled_dts_core: None,
        probe_dts_core: false,
        pcr_policy: PcrPolicy::Strict,
        input,
        following,
    })
}

fn load_entity(pool: &Budget, path: &Path, remaining: u64) -> Result<Bytes> {
    let metadata = path.metadata()?;
    let size = metadata.len();
    if !metadata.is_file() || size == 0 || size > remaining {
        return Err("input must be a bounded nonempty file".into());
    }
    let mut file = std::fs::File::open(path)?;
    let mut input = BudgetVec::try_filled(pool, 0, usize::try_from(size)?)?;
    file.read_exact(input.as_mut_slice())?;
    if file.read(&mut [0])? != 0 {
        return Err("input grew beyond its declared extent".into());
    }
    Ok(input.freeze().map_err(|error| error.error)?)
}

/// A further media entity, named relative to the first input's directory.
fn entity(first: &Path, name: &str) -> Result<PathBuf> {
    if name.is_empty() || name.starts_with('-') || name.contains(['/', '\\']) || name == ".." {
        return Err(format!("entity must be a file name next to the input: {name}").into());
    }
    Ok(first.with_file_name(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_dts_selection_requires_one_ts188_entity_without_a_pid() {
        let pool = Budget::new(1024 * 1024).unwrap();
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../mpegts/tests/data/ts188-basic.ts");
        let args = |values: &[&str]| values.iter().map(ToString::to_string).collect::<Vec<_>>();
        let automatic = parse_access_units(
            &pool,
            &path,
            &args(&["188", "7", "--probe-dts-core", "--ignore-pcr-reserved-bits"]),
        )
        .unwrap();
        assert!(automatic.probe_dts_core);
        assert!(automatic.unlabelled_dts_core.is_none());
        assert!(automatic.following.is_empty());
        let ordinary = parse_access_units(&pool, &path, &args(&["188", "7"])).unwrap();
        assert!(!ordinary.probe_dts_core);
        for options in [
            vec!["192", "7", "--probe-dts-core"],
            vec!["188", "7", "--dvb", "--probe-dts-core"],
            vec!["188", "7", "--dts-core=256", "--probe-dts-core"],
            vec!["188", "7", "other.ts", "--probe-dts-core"],
        ] {
            assert!(parse_access_units(&pool, &path, &args(&options)).is_err());
        }
    }
}
