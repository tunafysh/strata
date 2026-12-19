### v1.0.2

- Fixed Terraform provider manifests failing to deserialize the `[address]` table.
- Fixed incorrect executable paths in generated Terraform provider manifests.
- Improved Terraform provider discovery after installation.
- Implemented so when there are multiple registries defining the same provider it picks the first one.