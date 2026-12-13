use super::types::NerevarManifest;

pub fn manifests_differ(local: &NerevarManifest, remote: &NerevarManifest) -> bool {
    if local.generated_at != remote.generated_at {
        return true;
    }
    // The host moved to another TES3MP-NG release: the client has to install it even when no mod changed
    if local.tes3mp_release_tag != remote.tes3mp_release_tag {
        return true;
    }
    if local.total_download_bytes != remote.total_download_bytes {
        return true;
    }
    if local.shaders.total_download_bytes != remote.shaders.total_download_bytes {
        return true;
    }
    if local.packages.len() != remote.packages.len()
        || local.shaders.packages.len() != remote.shaders.packages.len()
    {
        return true;
    }

    let mut local_packages: Vec<_> = local.all_packages().collect();
    let mut remote_packages: Vec<_> = remote.all_packages().collect();
    local_packages.sort_by_key(|p| &p.id);
    remote_packages.sort_by_key(|p| &p.id);

    for (left, right) in local_packages.iter().zip(remote_packages.iter()) {
        if left.id != right.id
            || left.tree_checksum != right.tree_checksum
            || left.file_count != right.file_count
            || left.total_size_bytes != right.total_size_bytes
            || left.shader_kind != right.shader_kind
        {
            return true;
        }
    }

    if local.resolved.content != remote.resolved.content {
        return true;
    }

    if local.required_data_files != remote.required_data_files {
        return true;
    }

    if local.instance_settings != remote.instance_settings {
        return true;
    }

    false
}
