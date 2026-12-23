use std::time::Duration;

use anyhow::{Context, Result};
use colored::Colorize;

use crate::output::{print_error, print_info, print_success};

fn check_kubectl() -> Result<()> {
    let output = std::process::Command::new("kubectl")
        .args(["cluster-info"])
        .output();

    if output.is_err() || !output.as_ref().unwrap().status.success() {
        anyhow::bail!("Cannot connect to Kubernetes cluster. Check your kubeconfig.");
    }
    Ok(())
}

fn component_workload(component: &str) -> Result<&'static str> {
    match component {
        "api" => Ok("deployment/scrapix-api"),
        "frontier" => Ok("statefulset/scrapix-frontier"),
        "crawler" => Ok("statefulset/scrapix-worker-crawler"),
        "content" => Ok("statefulset/scrapix-worker-content"),
        _ => anyhow::bail!("Unknown component: {}", component),
    }
}

/// The kinds the engine's components and infrastructure run as.
const WORKLOADS: &str = "deployment,statefulset";

/// Selects the engine's own workloads, not its databases and broker.
const ALL_COMPONENTS: &str = "app.kubernetes.io/name in \
     (scrapix-api,scrapix-frontier,scrapix-worker-crawler,scrapix-worker-content)";

pub fn handle_k8s_deploy(namespace: &str, overlay: &str, json: bool) -> Result<()> {
    use std::process::Command;

    check_kubectl()?;

    let overlay_path = format!("deploy/kubernetes/overlays/{}", overlay);
    if !std::path::Path::new(&overlay_path).exists() {
        anyhow::bail!("Overlay not found: {}", overlay_path);
    }

    if !json {
        print_info(&format!(
            "Deploying to namespace '{}' (overlay: {})",
            namespace, overlay
        ));
    }

    // Create namespace
    let _ = Command::new("kubectl")
        .args([
            "create",
            "namespace",
            namespace,
            "--dry-run=client",
            "-o",
            "yaml",
        ])
        .stdout(std::process::Stdio::piped())
        .spawn()?
        .wait_with_output()
        .and_then(|output| {
            Command::new("kubectl")
                .args(["apply", "-f", "-"])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .and_then(|mut child| {
                    use std::io::Write;
                    child.stdin.as_mut().unwrap().write_all(&output.stdout)?;
                    child.wait()
                })
        });

    let status = Command::new("kubectl")
        .args(["apply", "-k", &overlay_path, "-n", namespace])
        .status()
        .context("Failed to apply kustomize")?;

    if !status.success() {
        anyhow::bail!("kubectl apply failed");
    }

    if !json {
        print_info("Waiting for the pods to be ready...");
    }

    let _ = Command::new("kubectl")
        .args([
            "rollout",
            "status",
            WORKLOADS,
            "-n",
            namespace,
            "--timeout=300s",
        ])
        .status();

    if json {
        println!(r#"{{"status": "deployed", "namespace": "{}"}}"#, namespace);
    } else {
        print_success("Deployment complete!");
    }

    Ok(())
}

pub fn handle_k8s_destroy(namespace: &str, overlay: &str, yes: bool, json: bool) -> Result<()> {
    use std::process::Command;

    check_kubectl()?;

    if !yes {
        eprintln!();
        eprintln!(
            "{} This will delete all Scrapix resources in namespace '{}'",
            "WARNING:".yellow().bold(),
            namespace
        );
        eprint!("Are you sure? (y/N) ");
        use std::io::Write;
        std::io::stderr().flush()?;

        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;

        if !input.trim().eq_ignore_ascii_case("y") {
            print_info("Cancelled");
            return Ok(());
        }
    }

    let overlay_path = format!("deploy/kubernetes/overlays/{}", overlay);

    let status = Command::new("kubectl")
        .args([
            "delete",
            "-k",
            &overlay_path,
            "-n",
            namespace,
            "--ignore-not-found",
        ])
        .status()
        .context("Failed to delete resources")?;

    if json {
        println!(r#"{{"status": "destroyed"}}"#);
    } else if status.success() {
        print_success("Resources deleted");
    } else {
        print_error("Some resources may not have been deleted");
    }

    Ok(())
}

pub fn handle_k8s_status(namespace: &str, watch: bool, json: bool) -> Result<()> {
    use std::process::Command;

    check_kubectl()?;

    if watch {
        let _ = Command::new("watch")
            .args([
                "-n",
                "2",
                "kubectl",
                "get",
                "pods,svc,deployments,statefulsets",
                "-n",
                namespace,
                "-o",
                "wide",
            ])
            .status();
        return Ok(());
    }

    if json {
        let output = Command::new("kubectl")
            .args([
                "get",
                "pods,svc,deployments,statefulsets",
                "-n",
                namespace,
                "-o",
                "json",
            ])
            .output()
            .context("Failed to get status")?;
        println!("{}", String::from_utf8_lossy(&output.stdout));
    } else {
        eprintln!("{}", "Workloads:".bold());
        let _ = Command::new("kubectl")
            .args(["get", WORKLOADS, "-n", namespace, "-o", "wide"])
            .status();
        eprintln!();

        eprintln!("{}", "Pods:".bold());
        let _ = Command::new("kubectl")
            .args(["get", "pods", "-n", namespace, "-o", "wide"])
            .status();
        eprintln!();

        eprintln!("{}", "Services:".bold());
        let _ = Command::new("kubectl")
            .args(["get", "svc", "-n", namespace])
            .status();
        eprintln!();

        eprintln!("{}", "Resource Usage:".bold());
        let _ = Command::new("kubectl")
            .args(["top", "pods", "-n", namespace])
            .status();
        eprintln!();
    }

    Ok(())
}

pub fn handle_k8s_logs(component: &str, namespace: &str, follow: bool) -> Result<()> {
    use std::process::Command;

    let mut args = vec!["logs", "-n", namespace, "--all-containers"];
    if component == "all" {
        // kubectl follows 5 pods at most by default.
        args.extend(["-l", ALL_COMPONENTS, "--prefix", "--max-log-requests=100"]);
    } else {
        args.push(component_workload(component)?);
    }
    if follow {
        args.push("-f");
    }

    check_kubectl()?;
    let status = Command::new("kubectl")
        .args(&args)
        .status()
        .context("Failed to read logs")?;
    if !status.success() {
        anyhow::bail!("Logs command failed");
    }
    Ok(())
}

pub fn handle_k8s_scale(component: &str, replicas: u32, namespace: &str, json: bool) -> Result<()> {
    use std::process::Command;

    if component == "api" && replicas > 1 {
        anyhow::bail!("The API keeps running jobs in memory: it runs as a single replica");
    }

    check_kubectl()?;
    let workload = component_workload(component)?;

    if !json {
        print_info(&format!("Scaling {} to {} replicas...", workload, replicas));
    }

    let status = Command::new("kubectl")
        .args([
            "scale",
            workload,
            "-n",
            namespace,
            &format!("--replicas={}", replicas),
        ])
        .status()
        .context("Failed to scale")?;

    if !status.success() {
        anyhow::bail!("Scale command failed");
    }

    let _ = Command::new("kubectl")
        .args([
            "rollout",
            "status",
            workload,
            "-n",
            namespace,
            "--timeout=120s",
        ])
        .status();

    if json {
        println!(
            r#"{{"component": "{}", "replicas": {}}}"#,
            component, replicas
        );
    } else {
        print_success(&format!("Scaled {} to {} replicas", workload, replicas));
    }

    Ok(())
}

pub fn handle_k8s_restart(component: &str, namespace: &str, json: bool) -> Result<()> {
    use std::process::Command;

    let mut args = vec!["rollout", "restart", "-n", namespace];
    if component == "all" {
        args.extend([WORKLOADS, "-l", ALL_COMPONENTS]);
    } else {
        args.push(component_workload(component)?);
    }

    check_kubectl()?;
    let status = Command::new("kubectl")
        .args(&args)
        .status()
        .context("Failed to restart")?;
    if !status.success() {
        anyhow::bail!("Restart command failed");
    }

    let _ = Command::new("kubectl")
        .args([
            "rollout",
            "status",
            WORKLOADS,
            "-n",
            namespace,
            "--timeout=120s",
        ])
        .status();

    if json {
        println!(r#"{{"status": "restarted", "component": "{}"}}"#, component);
    } else {
        print_success("Restart complete");
    }

    Ok(())
}

pub fn handle_k8s_port_forward(namespace: &str, json: bool) -> Result<()> {
    use std::process::Command;

    check_kubectl()?;

    // Kill existing port forwards
    let _ = Command::new("pkill")
        .args(["-f", "kubectl port-forward.*scrapix"])
        .status();

    let _ = Command::new("kubectl")
        .args([
            "port-forward",
            "-n",
            namespace,
            "svc/scrapix-api",
            "8080:8080",
        ])
        .spawn();

    let _ = Command::new("kubectl")
        .args([
            "port-forward",
            "-n",
            namespace,
            "svc/meilisearch",
            "7700:7700",
        ])
        .spawn();

    let _ = Command::new("kubectl")
        .args([
            "port-forward",
            "-n",
            namespace,
            "svc/redpanda-console",
            "8090:8080",
        ])
        .spawn();

    if json {
        println!(
            r#"{{"api": "localhost:8080", "meilisearch": "localhost:7700", "console": "localhost:8090"}}"#
        );
    } else {
        print_success("API Server: http://localhost:8080");
        print_success("Meilisearch: http://localhost:7700");
        print_success("Redpanda Console: http://localhost:8090");
        eprintln!();
        print_info("Port forwards active. Press Ctrl+C to stop.");
    }

    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn components_are_the_workloads_of_the_manifests() {
        let base = concat!(env!("CARGO_MANIFEST_DIR"), "/../../deploy/kubernetes/base");
        for (component, manifest) in [
            ("api", "api-deployment.yaml"),
            ("frontier", "frontier-statefulset.yaml"),
            ("crawler", "crawler-worker-statefulset.yaml"),
            ("content", "content-worker-statefulset.yaml"),
        ] {
            let (kind, name) = component_workload(component)
                .unwrap()
                .split_once('/')
                .unwrap();
            let manifest = std::fs::read_to_string(format!("{base}/{manifest}"))
                .unwrap()
                .to_lowercase();
            assert!(manifest.contains(&format!("\nkind: {kind}\n")));
            assert!(manifest.contains(&format!("\n  name: {name}\n")));
            // The label `ALL_COMPONENTS` selects.
            let label = format!("app.kubernetes.io/name: {name}\n");
            assert!(manifest.contains(&label));
            assert!(ALL_COMPONENTS.contains(name));
        }
    }

    #[test]
    fn the_api_is_not_scaled_out() {
        let error = handle_k8s_scale("api", 2, "scrapix", true).unwrap_err();
        assert!(error.to_string().contains("single replica"));
    }
}
