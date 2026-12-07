use anyhow::{anyhow, Result};

const GO_PLUGIN_VERSION: u8 = 1;
const PROVIDER_PROTOCOL_VERSION: u8 = 6;

pub fn parse_handshake(input: &str) -> Result<Handshake> {    
    let fields = input
        .trim()
        .strip_suffix('|')
        .unwrap_or(input)
        .split('|')
        .collect::<Vec<&str>>();

    if fields.len() != 6 {
        return Err(anyhow!("Invalid Terraform provider handshake"));
    }

    let handshake = Handshake {
        core_version: fields[0].parse()?,
        protocol_version: fields[1].parse()?,
        network: fields[2].to_string(),
        address: fields[3].to_string(),
        protocol: fields[4].to_string(),
    };

    if handshake.core_version != GO_PLUGIN_VERSION as u32 {
        return Err(anyhow!("Unsupported go-plugin core version"));
    }

    if handshake.protocol_version != PROVIDER_PROTOCOL_VERSION as u32 {
        return Err(anyhow!("Unsupported Terraform provider protocol version"));
    }

    if handshake.protocol != "grpc" {
        return Err(anyhow!("Unsupported provider transport protocol"));
    }

    Ok(handshake)
}

pub struct Handshake {
    pub core_version: u32,
    pub protocol_version: u32,
    pub network: String,
    pub address: String,
    pub protocol: String,
}

impl Default for Handshake {
    fn default() -> Self {
        Self {
            core_version: GO_PLUGIN_VERSION as u32,
            protocol_version: PROVIDER_PROTOCOL_VERSION as u32,
            network: String::new(),
            address: String::new(),
            protocol: String::new(),
        }
    }
}

pub struct Protocol {
    handshake: Handshake
}

impl Protocol {
    pub fn new(handshake: Handshake) -> Self {
        Self { handshake }
    }
}
