use anyhow::{Context, Result, bail};

pub const GO_PLUGIN_VERSION: u32 = 1;
pub const PROVIDER_PROTOCOL_VERSION: u32 = 6;
pub const LEGACY_PROVIDER_PROTOCOL_VERSION: u32 = 5;
pub const MAGIC_COOKIE_KEY: &str = "TF_PLUGIN_MAGIC_COOKIE";
pub const MAGIC_COOKIE_VALUE: &str =
    "d602bf8f470bc67ca7faa0386276bbdd4330efaf76d1a219cb4d6991ca9872b2";

/// Parsed stdout handshake line emitted by a go-plugin Terraform provider binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handshake {
    pub core_version: u32,
    pub protocol_version: u32,
    pub network: String,
    pub address: String,
    pub protocol: String,
}

impl Handshake {
    /// Parses and validates a `core|protocol|network|address|grpc|` handshake line.
    pub fn parse(line: &str) -> Result<Self> {
        let mut fields = line
            .trim_end_matches(['\r', '\n'])
            .split('|')
            .collect::<Vec<_>>();
        if fields.last() == Some(&"") {
            fields.pop();
        }
        if fields.len() != 5 {
            bail!("invalid Terraform provider handshake: expected five fields");
        }
        let handshake = Self {
            core_version: fields[0]
                .parse()
                .context("invalid go-plugin core version in Terraform handshake")?,
            protocol_version: fields[1]
                .parse()
                .context("invalid protocol version in Terraform handshake")?,
            network: fields[2].to_owned(),
            address: fields[3].to_owned(),
            protocol: fields[4].to_owned(),
        };

        if handshake.core_version != GO_PLUGIN_VERSION {
            bail!(
                "unsupported go-plugin core version {}; expected {}",
                handshake.core_version,
                GO_PLUGIN_VERSION
            );
        }
        if !matches!(
            handshake.protocol_version,
            LEGACY_PROVIDER_PROTOCOL_VERSION | PROVIDER_PROTOCOL_VERSION
        ) {
            bail!(
                "unsupported Terraform provider protocol version {}; Strata supports {} and {}",
                handshake.protocol_version,
                LEGACY_PROVIDER_PROTOCOL_VERSION,
                PROVIDER_PROTOCOL_VERSION
            );
        }
        if handshake.protocol != "grpc" {
            bail!(
                "unsupported Terraform provider transport `{}`; expected grpc",
                handshake.protocol
            );
        }
        if handshake.address.is_empty() {
            bail!("Terraform provider handshake contains an empty endpoint");
        }
        if !matches!(handshake.network.as_str(), "tcp" | "unix") {
            bail!(
                "unsupported Terraform provider network `{}`; expected tcp or unix",
                handshake.network
            );
        }

        Ok(handshake)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_handshake_with_trailing_delimiter() {
        let handshake = Handshake::parse("1|6|unix|/tmp/provider.sock|grpc|\n").unwrap();

        assert_eq!(handshake.protocol_version, 6);
        assert_eq!(handshake.network, "unix");
        assert_eq!(handshake.address, "/tmp/provider.sock");
    }

    #[test]
    fn accepts_legacy_protocol_v5_handshake() {
        let handshake = Handshake::parse("1|5|tcp|127.0.0.1:1234|grpc|").unwrap();

        assert_eq!(handshake.protocol_version, 5);
    }

    #[test]
    fn rejects_unsupported_protocol_versions() {
        let error = Handshake::parse("1|4|tcp|127.0.0.1:1234|grpc|").unwrap_err();

        assert!(error.to_string().contains("protocol version 4"));
    }

    #[test]
    fn rejects_malformed_and_non_grpc_handshakes() {
        assert!(Handshake::parse("not-a-handshake").is_err());
        assert!(Handshake::parse("1|6|tcp|127.0.0.1:1234|netrpc|").is_err());
    }
}
