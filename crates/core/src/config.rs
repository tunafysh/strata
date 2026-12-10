use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct StrataConfiguration {
    #[serde(rename = "strata-registries")]
    pub strata_registries: BTreeMap<String, String>,
    #[serde(rename = "terraform-registries")]
    pub terraform_registries: BTreeMap<String, String>,
}

impl Default for StrataConfiguration {
    fn default() -> Self {
        let mut strata_registries = BTreeMap::new();
        let mut terraform_registries = BTreeMap::new();

        strata_registries.insert(
            "strata".to_owned(),
            "https://raw.githubusercontent.com/tunafysh/strata_registry/main".to_owned(),
        );

        terraform_registries.insert(
            "opentofu".to_owned(),
            "https://registry.opentofu.org/".to_owned(),
        );
        terraform_registries.insert(
            "terraform".to_owned(),
            "https://registry.terraform.io/".to_owned(),
        );

        Self {
            strata_registries,
            terraform_registries,
        }
    }
}
