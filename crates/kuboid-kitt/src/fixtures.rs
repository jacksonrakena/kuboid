//! Synthetic test data shaped like the real KITT cache and agent kubeconfigs. Nothing here is
//! copied from a real machine: names reuse the public naming scheme, everything else is made up.

use std::fs;
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};

/// A registry record in the new flat schema.
pub(crate) fn flat_registry(name: &str, provider: &str, cloud_region: &str, cell: &str) -> String {
    let uid = name.rsplit('-').next().unwrap_or_default();
    let cloud = match provider {
        "gcp" => format!(
            r#""gcp":{{"location":"{cloud_region}","projectId":"example-project","projectNumber":"000000000000","workloadIdentityAudience":"example"}}"#
        ),
        _ => format!(
            r#""aws":{{"region":"{cloud_region}","vpcId":"vpc-00000000","awsAccountId":"000000000000","oidcProvider":"oidc.example.invalid/id/0"}}"#
        ),
    };
    format!(
        r#"{{
  "auth": {{"oidcPrefix":"kitt:","issuer":"https://issuer.example.invalid","uid":"{uid}","customer":"apollo","environment":"dev","region":"apse2","name":"{name}","groupMatch":"^kube-example-dl-all-(?P<accessLevel>[[:alnum:]]{{1,5}})$","namespaceTemplate":"","asapEnvironment":"prod"}},
  "cluster": {{"name":"{name}","serviceUuid":"00000000-0000-0000-0000-000000000000","tenant":"example","customer":"apollo","environment":"dev","managedBy":"kitt","platformEnvironment":"dev","perimeter":"commercial","ic":false,"cdp":true,"cell":"{cell}"}},
  "cloud": {{"provider":"{provider}",{cloud}}},
  "network": {{"segment":"customer","k8sApiProxyEndpoint":""}},
  "connection": {{"kubernetes":{{"caBundle":"LS0tLS1CRUdJTg==","serverEndpoints":[{{"serverAddress":"https://api.example.invalid"}}]}}}},
  "features": {{"managementPool":true,"serviceTargeting":false,"asapEnabled":true,"kdaEnabled":false,"accessController":true}}
}}"#
    )
}

/// A registry record in the old Kubernetes-style schema.
pub(crate) fn legacy_registry(name: &str, csp: &str, region: &str) -> String {
    let uid = name.rsplit('-').next().unwrap_or_default();
    format!(
        r#"{{
  "kind": "Cluster",
  "apiVersion": "clusterregistry.k8s.io/v1alpha1",
  "metadata": {{
    "name": "{name}",
    "labels": {{"customer":"apollo","environment":"stg","region":"{region}","csp":"{csp}","cloud_type":"eks","network_segment":"customer","tenant":"example","owning_team":"example","platform_environment":"stg","management-pool":"true"}},
    "annotations": {{
      "oidc.kitt-inf.net/name":"{name}","oidc.kitt-inf.net/uid":"{uid}","oidc.kitt-inf.net/customer":"apollo","oidc.kitt-inf.net/environment":"stg",
      "oidc.kitt-inf.net/region":"use1","oidc.kitt-inf.net/issuer":"https://issuer.example.invalid","oidc.kitt-inf.net/group-match":"^kube-example$",
      "oidc.kitt-inf.net/namespace-template":"","oidc.kitt-inf.net/asap-environment":"prod","oidc.kitt-inf.net/aws-account-id":"000000000000","oidc.kitt-inf.net/oidc-provider":"oidc.example.invalid/id/0"
    }}
  }},
  "spec": {{"kubernetesApiEndpoints":{{"caBundle":"LS0tLS1CRUdJTg==","serverEndpoints":[{{"clientCIDR":"0.0.0.0/0","serverAddress":"https://api.example.invalid"}}]}}}}
}}"#
    )
}

/// `config-<base64("level,namespace")>`, padded like the names the CLI writes.
pub(crate) fn config_name(level: &str, namespace: &str) -> String {
    format!("config-{}", STANDARD.encode(format!("{level},{namespace}")))
}

pub(crate) fn config_name_unpadded(level: &str, namespace: &str) -> String {
    format!("config-{}", STANDARD_NO_PAD.encode(format!("{level},{namespace}")))
}

/// Creates `<home>/cache/clusters/<customer>/<env>/<region>/<uid>/` with a registry record and
/// one (empty) kubeconfig file per grant. Returns the cluster directory.
pub(crate) fn add_cluster(home: &Path, name: &str, registry: &str, grants: &[(&str, &str)]) -> PathBuf {
    let parts: Vec<&str> = name.split('-').collect();
    let [customer, environment, region, uid] = parts.as_slice() else {
        panic!("fixture names are <customer>-<env>-<region>-<uid>")
    };
    let dir = home.join("cache").join("clusters").join(customer).join(environment).join(region).join(uid);
    fs::create_dir_all(&dir).expect("create cluster dir");
    fs::write(dir.join("registry"), registry).expect("write registry");
    for (level, namespace) in grants {
        fs::write(dir.join(config_name(level, namespace)), "").expect("write config");
    }
    dir
}

/// A KITT home with five clusters across both registry schemas, two customers, three
/// environments and both clouds.
pub(crate) fn kitt_home() -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("temp dir");
    let path = home.path();
    add_cluster(
        path,
        "apollo-prod-usw2-bhdw",
        &flat_registry("apollo-prod-usw2-bhdw", "aws", "us-west-2", ""),
        &[("devro", "default"), ("read", "default")],
    );
    add_cluster(
        path,
        "search-dev-apse2-pzm7",
        &flat_registry("search-dev-apse2-pzm7", "aws", "ap-southeast-2", ""),
        &[("read", "default"), ("local", "default")],
    );
    add_cluster(
        path,
        "apollo-stg-use1-788h",
        &legacy_registry("apollo-stg-use1-788h", "AWS", "us-east-1"),
        &[("read", "default"), ("admin", "default")],
    );
    add_cluster(
        path,
        "apollo-dev-usc1-pd03",
        &flat_registry("apollo-dev-usc1-pd03", "gcp", "us-central1", "cdp-pd0"),
        &[("read", "default"), ("read", "kube-system")],
    );
    add_cluster(
        path,
        "apollo-dev-apse2-2jzg",
        &flat_registry("apollo-dev-apse2-2jzg", "aws", "ap-southeast-2", ""),
        &[("admin", "default"), ("local", "default"), ("read", "default")],
    );
    home
}

/// Writes an agent kubeconfig like the ones `get-kubeconfig` issues, at
/// `<root>/kitt-agent-501/.agent-<id>`, and returns its path.
pub(crate) fn agent_kubeconfig(root: &Path, id: &str, context: &str, namespace: &str) -> PathBuf {
    let dir = root.join("kitt-agent-501");
    fs::create_dir_all(&dir).expect("create agent dir");
    let path = dir.join(format!(".agent-{id}"));
    fs::write(&path, agent_kubeconfig_yaml(&path, context, namespace)).expect("write kubeconfig");
    path
}

pub(crate) fn agent_kubeconfig_yaml(path: &Path, context: &str, namespace: &str) -> String {
    let uid = context.rsplit_once('.').map_or(context, |(name, _)| name).rsplit('-').next().unwrap_or_default();
    format!(
        r#"apiVersion: v1
kind: Config
clusters:
- name: {uid}
  cluster:
    server: https://127.0.0.1:6443
    tls-server-name: example.invalid
contexts:
- name: {context}
  context:
    cluster: {uid}
    user: {uid}
    namespace: {namespace}
current-context: {context}
users:
- name: {uid}
  user:
    exec:
      apiVersion: client.authentication.k8s.io/v1beta1
      command: atlas
      args: [kitt, agent, provide-credential]
      env:
      - name: KUBECONFIG
        value: {path}
      installHint: atlas kitt is required for authentication. Install it from go/kitt-cli
      interactiveMode: Never
      provideClusterInfo: false
"#,
        path = path.display()
    )
}
