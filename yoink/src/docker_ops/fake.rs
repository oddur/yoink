//! `FakeDockerOps`: scripted typed responses and a call log, so the
//! rest of the crate is testable without a daemon.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use bollard::models::ContainerCreateBody;
use tokio::sync::mpsc;

use super::{
    ContainerDetail, ContainerHealth, ContainerInfo, ContainerStats, DockerError, DockerEvent,
    DockerOps, DockerVersion, ExecResult, ExecSession, HostInfo, ImageIdentity, ImageStore,
    ImageTarStream, LogLine, NetworkDetail, NetworkInfo, OneShotResult, StoppedRemoval, VolumeInfo,
};
use crate::base::host::Host;

// ───── FakeDockerOps ────────────────────────────────────────────────────

/// Test double. Push scripted typed responses keyed by op kind, then assert
/// against `calls()` afterwards.
#[derive(Default)]
pub struct FakeDockerOps {
    state: Mutex<FakeState>,
}

#[derive(Default)]
struct FakeState {
    version: VecDeque<Result<DockerVersion, DockerError>>,
    host_info: VecDeque<Result<HostInfo, DockerError>>,
    host_time: VecDeque<Result<i64, DockerError>>,
    /// Host address → the `image_store` answer. A host that is not
    /// here answers with an error, as a daemon that `docker info`
    /// cannot reach.
    image_stores: HashMap<String, ImageStore>,
    container_stats: VecDeque<Result<ContainerStats, DockerError>>,
    ensure_network: VecDeque<Result<bool, DockerError>>,
    pull_image: VecDeque<Result<(), DockerError>>,
    /// `(image, serveraddress of the credentials)` for each pull, in
    /// call order. `None` is an anonymous pull.
    pull_auth: Vec<(String, Option<String>)>,
    /// Host address → how long each `pull_image` on that host takes.
    /// For tests that need one slow host.
    pull_delays: HashMap<String, Duration>,
    load_image: VecDeque<Result<(), DockerError>>,
    build_image: VecDeque<Result<(), DockerError>>,
    /// `image:tag` → presence flag. Defaults `false` so existing tests
    /// (which expect pulls to actually fire) keep working. After a
    /// successful `build_image` the entry is upserted to `true`.
    images_present: HashMap<String, bool>,
    /// `image:tag` → the answer of `image_identity`.
    image_identities: HashMap<String, ImageIdentity>,
    list_containers: VecDeque<Result<Vec<ContainerInfo>, DockerError>>,
    create_container: VecDeque<Result<String, DockerError>>,
    start_container: VecDeque<Result<(), DockerError>>,
    stop_container: VecDeque<Result<(), DockerError>>,
    force_remove_container: VecDeque<Result<(), DockerError>>,
    remove_stopped_container: VecDeque<Result<StoppedRemoval, DockerError>>,
    healthcheck: VecDeque<Result<u16, DockerError>>,
    healthcheck_tcp: VecDeque<Result<(), DockerError>>,
    exec_oneshot: VecDeque<Result<ExecResult, DockerError>>,
    /// How long each `exec_oneshot` takes before it answers. For tests
    /// of a command that does not exit.
    exec_oneshot_delay: Option<Duration>,
    /// Delays for the next `exec_oneshot` calls, one for each call.
    /// They win over `exec_oneshot_delay`. A call that a timeout drops
    /// during its delay uses its delay but no answer.
    exec_oneshot_delays: VecDeque<Duration>,
    /// Answers of `container_health`, in call order.
    container_health: VecDeque<Result<Option<ContainerHealth>, DockerError>>,
    fetch_logs: VecDeque<Result<Vec<String>, DockerError>>,
    one_shot: VecDeque<Result<OneShotResult, DockerError>>,
    event_streams: VecDeque<Vec<DockerEvent>>,
    log_streams: VecDeque<Vec<LogLine>>,
    /// Container name → the `inspect_container` answer. A name that
    /// is not here gets an empty detail.
    inspect: HashMap<String, ContainerDetail>,
    /// Container names whose `inspect_container` fails.
    inspect_errors: Vec<String>,
    /// Network name → the `inspect_network` answer on each host.
    /// `create_network` adds to it. A name that is not here does not
    /// exist.
    networks: HashMap<String, NetworkDetail>,
    /// `(host address, network)` of each `remove_network`: the network
    /// of `networks` does not exist on that host any more. Each host
    /// has its own networks, as each Docker daemon does.
    removed_networks: HashSet<(String, String)>,
    /// Network name → the `list_containers_on_network` answer. A name
    /// that is not here has no containers.
    network_containers: HashMap<String, Vec<ContainerInfo>>,
    /// Container name → the body of the last `create_container`.
    created_bodies: HashMap<String, ContainerCreateBody>,
    /// `(container, network, endpoint)` of every
    /// `connect_container_network`, in call order.
    connected: Vec<(String, String, bollard::models::EndpointSettings)>,
    /// Remote port → local port of `forward_loopback`. A remote port
    /// that is not here cannot be reached.
    forwards: HashMap<u16, u16>,
    /// Remote port → the number of next `forward_loopback` calls to it
    /// that fail, as a dropped SSH tunnel does.
    forward_failures: HashMap<u16, usize>,
    /// Host address → the containers on that host, for the stateful
    /// mode of [`FakeDockerOps::set_host_containers`]. A host that is
    /// not here uses the scripted queues only.
    host_containers: HashMap<String, Vec<ContainerInfo>>,
    /// Host addresses whose every container, network and volume call
    /// fails, as an unreachable daemon does.
    failing_hosts: HashSet<String>,
    /// Volume names whose `remove_volume` fails with a 409, as for a
    /// volume that a container still uses.
    volumes_in_use: HashSet<String>,
    /// Host address → the volumes on that host. `list_volumes` answers
    /// from it and `remove_volume` takes the volume out. A host that is
    /// not here has no volumes to list, and each remove succeeds.
    host_volumes: HashMap<String, BTreeSet<String>>,
    /// `(host address, path)` → the bytes of a file that
    /// `write_container_file` wrote. The path is the same in every
    /// container of the host, as for a named volume.
    container_files: HashMap<(String, String), Vec<u8>>,
    calls: Vec<RecordedCall>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedCall {
    Version(Host),
    HostInfo(Host),
    HostTime(Host),
    ImageStore(Host),
    ContainerStats(Host, String),
    EnsureNetwork(Host, String),
    /// `(host, container, network)`.
    DisconnectContainerNetwork(Host, String, String),
    CreateNetwork(Host, String, std::collections::BTreeMap<String, String>),
    PullImage(Host, String, String),
    LoadImage(Host),
    BuildImage(Host, String, usize),
    ListContainersByLabel(Host, String),
    ListRunningContainers(Host),
    /// `(host, network)`.
    ListContainersOnNetwork(Host, String),
    CreateContainer(Host, String),
    StartContainer(Host, String),
    StopContainer(Host, String, Duration),
    ForceRemoveContainer(Host, String),
    RemoveStoppedContainer(Host, String),
    Healthcheck(Host, String, String, u16, String),
    HealthcheckTcp(Host, String, String, u16),
    ExecOneshot(Host, String, Vec<String>),
    FetchRecentLogs(Host, String, u32),
    OpenLogStream(Host, String),
    RunOneShot(Host, String),
    SubscribeEvents(Host),
    /// `(host, remote port)`.
    ForwardLoopback(Host, u16),
    /// `(host, network)`.
    RemoveNetwork(Host, String),
    /// `(host, volume, force)`.
    RemoveVolume(Host, String, bool),
    /// `(host, container, path)`.
    ReadContainerFile(Host, String, String),
    /// `(host, container, path)`.
    WriteContainerFile(Host, String, String),
}

impl FakeDockerOps {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().expect("FakeDockerOps mutex poisoned")
    }

    pub fn push_version(&self, v: Result<DockerVersion, DockerError>) {
        self.lock().version.push_back(v);
    }
    pub fn push_host_info(&self, v: Result<HostInfo, DockerError>) {
        self.lock().host_info.push_back(v);
    }
    pub fn push_host_time(&self, v: Result<i64, DockerError>) {
        self.lock().host_time.push_back(v);
    }
    /// Set the image store that `image_store` reports for `host_address`.
    pub fn set_image_store(&self, host_address: &str, store: ImageStore) {
        self.lock().image_stores.insert(host_address.into(), store);
    }
    pub fn push_container_stats(&self, v: Result<ContainerStats, DockerError>) {
        self.lock().container_stats.push_back(v);
    }
    pub fn push_ensure_network(&self, v: Result<bool, DockerError>) {
        self.lock().ensure_network.push_back(v);
    }
    pub fn push_pull_image(&self, v: Result<(), DockerError>) {
        self.lock().pull_image.push_back(v);
    }
    /// Make every `pull_image` on `host_address` take `delay` (tokio
    /// time, so a paused-time test can step through it).
    pub fn delay_pulls_on(&self, host_address: &str, delay: Duration) {
        self.lock().pull_delays.insert(host_address.into(), delay);
    }
    pub fn push_build_image(&self, v: Result<(), DockerError>) {
        self.lock().build_image.push_back(v);
    }
    /// Mark `image:tag` as already present so `image_present` returns
    /// `true` and the caller skips its pull/build.
    pub fn mark_image_present(&self, image: &str, tag: &str) {
        let key = crate::base::image::image_reference(image, tag);
        self.lock().images_present.insert(key, true);
    }
    /// Make `image_identity` of `image:tag` return `id` (no
    /// `RepoDigests`). Without this, it returns `None`.
    pub fn set_image_id(&self, image: &str, tag: &str, id: &str) {
        let key = crate::base::image::image_reference(image, tag);
        let identity = ImageIdentity {
            id: id.into(),
            repo_digests: Vec::new(),
        };
        self.lock().image_identities.insert(key, identity);
    }
    pub fn push_list_containers(&self, v: Result<Vec<ContainerInfo>, DockerError>) {
        self.lock().list_containers.push_back(v);
    }
    pub fn push_create_container(&self, v: Result<String, DockerError>) {
        self.lock().create_container.push_back(v);
    }
    pub fn push_start_container(&self, v: Result<(), DockerError>) {
        self.lock().start_container.push_back(v);
    }
    pub fn push_stop_container(&self, v: Result<(), DockerError>) {
        self.lock().stop_container.push_back(v);
    }
    pub fn push_force_remove(&self, v: Result<(), DockerError>) {
        self.lock().force_remove_container.push_back(v);
    }
    pub fn push_remove_stopped(&self, v: Result<StoppedRemoval, DockerError>) {
        self.lock().remove_stopped_container.push_back(v);
    }
    pub fn push_healthcheck(&self, v: Result<u16, DockerError>) {
        self.lock().healthcheck.push_back(v);
    }
    pub fn push_healthcheck_tcp(&self, v: Result<(), DockerError>) {
        self.lock().healthcheck_tcp.push_back(v);
    }
    pub fn push_exec_oneshot(&self, v: Result<ExecResult, DockerError>) {
        self.lock().exec_oneshot.push_back(v);
    }
    pub fn set_exec_oneshot_delay(&self, delay: Duration) {
        self.lock().exec_oneshot_delay = Some(delay);
    }
    pub fn push_exec_oneshot_delay(&self, delay: Duration) {
        self.lock().exec_oneshot_delays.push_back(delay);
    }
    pub fn push_container_health(&self, v: Result<Option<ContainerHealth>, DockerError>) {
        self.lock().container_health.push_back(v);
    }
    pub fn push_fetch_logs(&self, v: Result<Vec<String>, DockerError>) {
        self.lock().fetch_logs.push_back(v);
    }
    pub fn push_log_stream(&self, lines: Vec<LogLine>) {
        self.lock().log_streams.push_back(lines);
    }
    pub fn push_one_shot(&self, v: Result<OneShotResult, DockerError>) {
        self.lock().one_shot.push_back(v);
    }
    pub fn push_event_stream(&self, events: Vec<DockerEvent>) {
        self.lock().event_streams.push_back(events);
    }
    /// Make `network` exist with `detail`.
    pub fn set_network(&self, network: &str, detail: NetworkDetail) {
        self.lock().networks.insert(network.into(), detail);
    }
    /// Answer every `list_containers_on_network` for `network` with
    /// `containers`.
    pub fn set_network_containers(&self, network: &str, containers: Vec<ContainerInfo>) {
        self.lock()
            .network_containers
            .insert(network.into(), containers);
    }
    /// Make `forward_loopback` to `remote_port` on any host connect to
    /// `127.0.0.1:<local_port>` of the test, for example a test HTTP
    /// server.
    pub fn forward_loopback_to(&self, remote_port: u16, local_port: u16) {
        self.lock().forwards.insert(remote_port, local_port);
    }
    /// Make the next `n` calls of `forward_loopback` to `remote_port`
    /// fail, also when [`Self::forward_loopback_to`] maps the port.
    pub fn fail_forwards(&self, remote_port: u16, n: usize) {
        self.lock().forward_failures.insert(remote_port, n);
    }
    /// Make every `inspect_container` for `name` fail.
    pub fn fail_inspect(&self, name: &str) {
        self.lock().inspect_errors.push(name.into());
    }
    /// Answer every `inspect_container` for `detail.name` with `detail`.
    pub fn set_inspect(&self, detail: ContainerDetail) {
        self.lock().inspect.insert(detail.name.clone(), detail);
    }

    /// Stateful mode for `host_address`: the container calls on that
    /// host answer from `containers` when their scripted queue is
    /// empty. A label listing filters by `yoink.managed=true`,
    /// `yoink.service=<name>` or the admin relay role. A stop marks the
    /// container `exited`, a force remove takes it out, a create or
    /// start returns `Ok` (a create returns the id `<name>-id`) and
    /// adds nothing.
    pub fn set_host_containers(&self, host_address: &str, containers: Vec<ContainerInfo>) {
        self.lock()
            .host_containers
            .insert(host_address.into(), containers);
    }
    /// The containers on `host_address` in stateful mode.
    #[must_use]
    pub fn host_containers(&self, host_address: &str) -> Vec<ContainerInfo> {
        self.lock()
            .host_containers
            .get(host_address)
            .cloned()
            .unwrap_or_default()
    }
    /// Make every container, network and volume call on
    /// `host_address` fail, as for an unreachable daemon.
    pub fn fail_host(&self, host_address: &str) {
        self.lock().failing_hosts.insert(host_address.into());
    }
    /// Make `remove_volume` of `name` fail with a 409.
    pub fn set_volume_in_use(&self, name: &str) {
        self.lock().volumes_in_use.insert(name.into());
    }
    /// Make the volumes `names` exist on `host_address`.
    pub fn set_host_volumes(&self, host_address: &str, names: &[&str]) {
        self.lock().host_volumes.insert(
            host_address.into(),
            names.iter().map(|n| (*n).to_string()).collect(),
        );
    }
    /// The volumes on `host_address`, see [`Self::set_host_volumes`].
    #[must_use]
    pub fn host_volumes(&self, host_address: &str) -> Vec<String> {
        self.lock()
            .host_volumes
            .get(host_address)
            .map(|v| v.iter().cloned().collect())
            .unwrap_or_default()
    }

    #[must_use]
    /// `(image, registry the credentials were for)` for each pull.
    pub fn pull_auth(&self) -> Vec<(String, Option<String>)> {
        self.lock().pull_auth.clone()
    }

    pub fn calls(&self) -> Vec<RecordedCall> {
        self.lock().calls.clone()
    }

    /// The body of the last `create_container` for `name`.
    #[must_use]
    pub fn created_body(&self, name: &str) -> Option<ContainerCreateBody> {
        self.lock().created_bodies.get(name).cloned()
    }

    /// Put `bytes` at `path` on `host`, as a write by
    /// `write_container_file` does.
    pub fn set_container_file(&self, host_address: &str, path: &str, bytes: &[u8]) {
        self.lock()
            .container_files
            .insert((host_address.into(), path.into()), bytes.to_vec());
    }
    /// The file at `path` on `host`.
    #[must_use]
    pub fn container_file(&self, host_address: &str, path: &str) -> Option<Vec<u8>> {
        self.lock()
            .container_files
            .get(&(host_address.to_string(), path.to_string()))
            .cloned()
    }
    /// `(container, network, endpoint)` of every
    /// `connect_container_network`, in call order.
    #[must_use]
    pub fn connected_endpoints(&self) -> Vec<(String, String, bollard::models::EndpointSettings)> {
        self.lock().connected.clone()
    }
}

fn pop<T>(q: &mut VecDeque<Result<T, DockerError>>, name: &'static str) -> Result<T, DockerError> {
    q.pop_front()
        .unwrap_or(Err(DockerError::FakeExhausted(name)))
}

impl FakeState {
    /// The error of a host from [`FakeDockerOps::fail_host`].
    fn host_failure(&self, host: &Host) -> Option<DockerError> {
        self.failing_hosts
            .contains(&host.address)
            .then(|| DockerError::Invalid(format!("fake: host {} is down", host.address)))
    }

    /// The containers of `host` in stateful mode that match `label`.
    fn stateful_by_label(&self, host: &Host, label: &str) -> Option<Vec<ContainerInfo>> {
        let containers = self.host_containers.get(&host.address)?;
        // The label filter and the check of `proxy::relay`, which is
        // above this layer.
        let is_relay = |c: &ContainerInfo| {
            c.name == crate::config::ADMIN_RELAY_NAME && c.yoink_service.is_none()
        };
        Some(
            containers
                .iter()
                .filter(|c| match label.split_once('=') {
                    _ if label == "yoink.managed=true" => true,
                    Some(("yoink.role", "proxy-admin-relay")) => is_relay(c),
                    Some(("yoink.service", name)) => c.yoink_service.as_deref() == Some(name),
                    _ => false,
                })
                .cloned()
                .collect(),
        )
    }

    /// The running containers of `host` in stateful mode that are on
    /// `network`.
    fn stateful_on_network(&self, host: &Host, network: &str, running_only: bool) -> Vec<String> {
        self.host_containers
            .get(&host.address)
            .into_iter()
            .flatten()
            .filter(|c| c.networks.iter().any(|n| n == network))
            .filter(|c| !running_only || c.is_running())
            .map(|c| c.name.clone())
            .collect()
    }
}

#[async_trait]
impl DockerOps for FakeDockerOps {
    async fn version(&self, host: &Host) -> Result<DockerVersion, DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::Version(host.clone()));
        pop(&mut s.version, "version")
    }
    async fn forward_loopback(
        &self,
        host: &Host,
        remote_port: u16,
        ready_timeout: Duration,
    ) -> Result<super::LoopbackForward, crate::ssh::tunnel::TunnelError> {
        let mut s = self.lock();
        s.calls
            .push(RecordedCall::ForwardLoopback(host.clone(), remote_port));
        let fail = match s.forward_failures.get_mut(&remote_port) {
            Some(n) if *n > 0 => {
                *n -= 1;
                true
            }
            _ => false,
        };
        match s.forwards.get(&remote_port).filter(|_| !fail) {
            Some(local) => Ok(super::LoopbackForward::new(*local, Box::new(()))),
            None => Err(crate::ssh::tunnel::TunnelError::NotReady {
                host: host.address.clone(),
                remote_port,
                timeout: ready_timeout,
            }),
        }
    }
    async fn host_info(&self, host: &Host) -> Result<HostInfo, DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::HostInfo(host.clone()));
        pop(&mut s.host_info, "host_info")
    }
    async fn image_store(&self, host: &Host) -> Result<ImageStore, DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::ImageStore(host.clone()));
        s.image_stores
            .get(&host.address)
            .copied()
            .ok_or(DockerError::FakeExhausted("image_store"))
    }
    async fn host_time_unix(&self, host: &Host) -> Result<i64, DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::HostTime(host.clone()));
        pop(&mut s.host_time, "host_time_unix")
    }
    async fn container_stats(
        &self,
        host: &Host,
        name: &str,
    ) -> Result<ContainerStats, DockerError> {
        let mut s = self.lock();
        s.calls
            .push(RecordedCall::ContainerStats(host.clone(), name.into()));
        pop(&mut s.container_stats, "container_stats")
    }
    async fn inspect_container(
        &self,
        _host: &Host,
        name: &str,
    ) -> Result<ContainerDetail, DockerError> {
        let s = self.lock();
        if s.inspect_errors.iter().any(|n| n == name) {
            return Err(DockerError::FakeExhausted("inspect_container"));
        }
        let detail = s.inspect.get(name).cloned();
        drop(s);
        Ok(detail.unwrap_or_else(|| ContainerDetail {
            name: name.into(),
            ..Default::default()
        }))
    }
    async fn container_health(
        &self,
        _host: &Host,
        _name: &str,
    ) -> Result<Option<ContainerHealth>, DockerError> {
        pop(&mut self.lock().container_health, "container_health")
    }
    async fn list_networks(&self, _host: &Host) -> Result<Vec<NetworkInfo>, DockerError> {
        Ok(Vec::new())
    }
    async fn inspect_network(
        &self,
        host: &Host,
        network: &str,
    ) -> Result<Option<NetworkDetail>, DockerError> {
        let s = self.lock();
        if let Some(e) = s.host_failure(host) {
            return Err(e);
        }
        let removed = s
            .removed_networks
            .contains(&(host.address.clone(), network.to_string()));
        let Some(mut detail) = s.networks.get(network).filter(|_| !removed).cloned() else {
            return Ok(None);
        };
        for name in s.stateful_on_network(host, network, true) {
            if !detail.containers.contains(&name) {
                detail.containers.push(name);
            }
        }
        Ok(Some(detail))
    }
    async fn create_network(
        &self,
        host: &Host,
        network: &str,
        labels: &std::collections::BTreeMap<String, String>,
    ) -> Result<bool, DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::CreateNetwork(
            host.clone(),
            network.into(),
            labels.clone(),
        ));
        let removed = s
            .removed_networks
            .remove(&(host.address.clone(), network.to_string()));
        if s.networks.contains_key(network) {
            return Ok(removed);
        }
        let detail = NetworkDetail {
            labels: labels.clone(),
            ..NetworkDetail::default()
        };
        s.networks.insert(network.into(), detail);
        Ok(true)
    }
    async fn connect_container_network(
        &self,
        _host: &Host,
        container: &str,
        network: &str,
        endpoint: bollard::models::EndpointSettings,
    ) -> Result<(), DockerError> {
        self.lock()
            .connected
            .push((container.into(), network.into(), endpoint));
        Ok(())
    }
    async fn disconnect_container_network(
        &self,
        host: &Host,
        container: &str,
        network: &str,
    ) -> Result<(), DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::DisconnectContainerNetwork(
            host.clone(),
            container.into(),
            network.into(),
        ));
        if let Some(detail) = s.networks.get_mut(network) {
            detail.containers.retain(|c| c != container);
        }
        Ok(())
    }
    async fn list_volumes(&self, host: &Host) -> Result<Vec<VolumeInfo>, DockerError> {
        let s = self.lock();
        if let Some(e) = s.host_failure(host) {
            return Err(e);
        }
        Ok(s.host_volumes
            .get(&host.address)
            .into_iter()
            .flatten()
            .map(|name| VolumeInfo {
                host: host.address.clone(),
                name: name.clone(),
                driver: "local".into(),
                mountpoint: String::new(),
                created: None,
            })
            .collect())
    }
    async fn remove_network(&self, host: &Host, name: &str) -> Result<(), DockerError> {
        let mut s = self.lock();
        s.calls
            .push(RecordedCall::RemoveNetwork(host.clone(), name.into()));
        if let Some(e) = s.host_failure(host) {
            return Err(e);
        }
        s.removed_networks
            .insert((host.address.clone(), name.to_string()));
        Ok(())
    }
    async fn remove_volume(
        &self,
        host: &Host,
        name: &str,
        force: bool,
    ) -> Result<bool, DockerError> {
        let mut s = self.lock();
        s.calls
            .push(RecordedCall::RemoveVolume(host.clone(), name.into(), force));
        if let Some(e) = s.host_failure(host) {
            return Err(e);
        }
        if s.volumes_in_use.contains(name) {
            return Err(DockerError::Bollard {
                host: host.address.clone(),
                error: bollard::errors::Error::DockerResponseServerError {
                    status_code: 409,
                    message: format!("volume {name} is in use"),
                },
            });
        }
        Ok(s.host_volumes
            .get_mut(&host.address)
            .is_none_or(|volumes| volumes.remove(name)))
    }
    async fn ensure_network(&self, host: &Host, network: &str) -> Result<bool, DockerError> {
        let mut s = self.lock();
        s.calls
            .push(RecordedCall::EnsureNetwork(host.clone(), network.into()));
        pop(&mut s.ensure_network, "ensure_network")
    }
    async fn pull_image(
        &self,
        host: &Host,
        image: &str,
        tag: &str,
        credentials: Option<bollard::auth::DockerCredentials>,
    ) -> Result<(), DockerError> {
        let delay = {
            let mut s = self.lock();
            s.pull_auth
                .push((image.into(), credentials.and_then(|c| c.serveraddress)));
            s.calls.push(RecordedCall::PullImage(
                host.clone(),
                image.into(),
                tag.into(),
            ));
            s.pull_delays.get(&host.address).copied()
        };
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        pop(&mut self.lock().pull_image, "pull_image")
    }
    async fn image_present(
        &self,
        host: &Host,
        image: &str,
        tag: &str,
    ) -> Result<bool, DockerError> {
        let key = crate::base::image::image_reference(image, tag);
        let s = self.lock();
        if let Some(e) = s.host_failure(host) {
            return Err(e);
        }
        Ok(*s.images_present.get(&key).unwrap_or(&false))
    }
    async fn image_identity(
        &self,
        host: &Host,
        image: &str,
        tag: &str,
    ) -> Result<Option<ImageIdentity>, DockerError> {
        let key = crate::base::image::image_reference(image, tag);
        let s = self.lock();
        if let Some(e) = s.host_failure(host) {
            return Err(e);
        }
        Ok(s.image_identities.get(&key).cloned())
    }
    async fn load_image(&self, host: &Host, _body: ImageTarStream) -> Result<(), DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::LoadImage(host.clone()));
        pop(&mut s.load_image, "load_image")
    }
    async fn build_image(
        &self,
        host: &Host,
        tag: &str,
        context_tar: bytes::Bytes,
    ) -> Result<(), DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::BuildImage(
            host.clone(),
            tag.into(),
            context_tar.len(),
        ));
        let result = pop(&mut s.build_image, "build_image");
        if result.is_ok() {
            // Successful build leaves the image present for subsequent
            // `image_present` checks — mirrors real docker behavior.
            s.images_present.insert(tag.into(), true);
        }
        result
    }
    async fn list_containers_by_label(
        &self,
        host: &Host,
        label: &str,
    ) -> Result<Vec<ContainerInfo>, DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::ListContainersByLabel(
            host.clone(),
            label.into(),
        ));
        if let Some(e) = s.host_failure(host) {
            return Err(e);
        }
        if s.list_containers.is_empty()
            && let Some(found) = s.stateful_by_label(host, label)
        {
            return Ok(found);
        }
        pop(&mut s.list_containers, "list_containers_by_label")
    }
    async fn list_containers_on_network(
        &self,
        host: &Host,
        network: &str,
    ) -> Result<Vec<ContainerInfo>, DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::ListContainersOnNetwork(
            host.clone(),
            network.into(),
        ));
        if let Some(e) = s.host_failure(host) {
            return Err(e);
        }
        let mut found = s
            .network_containers
            .get(network)
            .cloned()
            .unwrap_or_default();
        let stateful = s.stateful_on_network(host, network, false);
        if let Some(containers) = s.host_containers.get(&host.address) {
            found.extend(
                containers
                    .iter()
                    .filter(|c| stateful.contains(&c.name))
                    .cloned(),
            );
        }
        Ok(found)
    }
    async fn list_running_containers(
        &self,
        host: &Host,
    ) -> Result<Vec<ContainerInfo>, DockerError> {
        let mut s = self.lock();
        s.calls
            .push(RecordedCall::ListRunningContainers(host.clone()));
        if let Some(e) = s.host_failure(host) {
            return Err(e);
        }
        if s.list_containers.is_empty()
            && let Some(containers) = s.host_containers.get(&host.address)
        {
            return Ok(containers
                .iter()
                .filter(|c| c.is_running())
                .cloned()
                .collect());
        }
        pop(&mut s.list_containers, "list_running_containers")
    }
    async fn create_container(
        &self,
        host: &Host,
        name: &str,
        body: ContainerCreateBody,
    ) -> Result<String, DockerError> {
        let mut s = self.lock();
        s.created_bodies.insert(name.into(), body);
        s.calls
            .push(RecordedCall::CreateContainer(host.clone(), name.into()));
        if let Some(e) = s.host_failure(host) {
            return Err(e);
        }
        if s.create_container.is_empty() && s.host_containers.contains_key(&host.address) {
            return Ok(format!("{name}-id"));
        }
        pop(&mut s.create_container, "create_container")
    }
    async fn start_container(&self, host: &Host, name: &str) -> Result<(), DockerError> {
        let mut s = self.lock();
        s.calls
            .push(RecordedCall::StartContainer(host.clone(), name.into()));
        if let Some(e) = s.host_failure(host) {
            return Err(e);
        }
        if s.start_container.is_empty() && s.host_containers.contains_key(&host.address) {
            return Ok(());
        }
        pop(&mut s.start_container, "start_container")
    }
    async fn stop_container(
        &self,
        host: &Host,
        name: &str,
        drain: Duration,
    ) -> Result<(), DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::StopContainer(
            host.clone(),
            name.into(),
            drain,
        ));
        if let Some(e) = s.host_failure(host) {
            return Err(e);
        }
        if s.stop_container.is_empty()
            && let Some(containers) = s.host_containers.get_mut(&host.address)
        {
            for c in containers.iter_mut().filter(|c| c.name == name) {
                c.state = super::ContainerState::Exited;
            }
            return Ok(());
        }
        pop(&mut s.stop_container, "stop_container")
    }
    async fn force_remove_container(&self, host: &Host, name: &str) -> Result<(), DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::ForceRemoveContainer(
            host.clone(),
            name.into(),
        ));
        if let Some(e) = s.host_failure(host) {
            return Err(e);
        }
        if s.force_remove_container.is_empty()
            && let Some(containers) = s.host_containers.get_mut(&host.address)
        {
            containers.retain(|c| c.name != name);
            return Ok(());
        }
        pop(&mut s.force_remove_container, "force_remove_container")
    }
    async fn remove_stopped_container(
        &self,
        host: &Host,
        name: &str,
    ) -> Result<StoppedRemoval, DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::RemoveStoppedContainer(
            host.clone(),
            name.into(),
        ));
        pop(&mut s.remove_stopped_container, "remove_stopped_container")
    }
    async fn kill_container(&self, _host: &Host, _name: &str) -> Result<(), DockerError> {
        Ok(())
    }
    async fn healthcheck(
        &self,
        host: &Host,
        network: &str,
        target: &str,
        port: u16,
        path: &str,
    ) -> Result<u16, DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::Healthcheck(
            host.clone(),
            network.into(),
            target.into(),
            port,
            path.into(),
        ));
        pop(&mut s.healthcheck, "healthcheck")
    }
    async fn healthcheck_tcp(
        &self,
        host: &Host,
        network: &str,
        target: &str,
        port: u16,
    ) -> Result<(), DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::HealthcheckTcp(
            host.clone(),
            network.into(),
            target.into(),
            port,
        ));
        pop(&mut s.healthcheck_tcp, "healthcheck_tcp")
    }
    async fn read_container_file(
        &self,
        host: &Host,
        container: &str,
        path: &str,
    ) -> Result<Option<Vec<u8>>, DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::ReadContainerFile(
            host.clone(),
            container.into(),
            path.into(),
        ));
        if let Some(e) = s.host_failure(host) {
            return Err(e);
        }
        Ok(s.container_files
            .get(&(host.address.clone(), path.to_string()))
            .cloned())
    }
    async fn write_container_file(
        &self,
        host: &Host,
        container: &str,
        dir: &str,
        name: &str,
        bytes: &[u8],
    ) -> Result<(), DockerError> {
        let mut s = self.lock();
        let path = format!("{}/{name}", dir.trim_end_matches('/'));
        s.calls.push(RecordedCall::WriteContainerFile(
            host.clone(),
            container.into(),
            path.clone(),
        ));
        if let Some(e) = s.host_failure(host) {
            return Err(e);
        }
        s.container_files
            .insert((host.address.clone(), path), bytes.to_vec());
        Ok(())
    }
    async fn exec_oneshot(
        &self,
        host: &Host,
        container: &str,
        cmd: Vec<String>,
    ) -> Result<ExecResult, DockerError> {
        let delay = {
            let mut s = self.lock();
            s.calls.push(RecordedCall::ExecOneshot(
                host.clone(),
                container.into(),
                cmd,
            ));
            s.exec_oneshot_delays.pop_front().or(s.exec_oneshot_delay)
        };
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        pop(&mut self.lock().exec_oneshot, "exec_oneshot")
    }
    async fn exec_interactive(
        &self,
        _host: &Host,
        _container: &str,
        _cmd: Vec<String>,
        _rows: u16,
        _cols: u16,
    ) -> Result<ExecSession, DockerError> {
        Err(DockerError::Invalid(
            "exec_interactive not supported by FakeDockerOps".into(),
        ))
    }
    async fn resize_exec(
        &self,
        _host: &Host,
        _exec_id: &str,
        _rows: u16,
        _cols: u16,
    ) -> Result<(), DockerError> {
        Ok(())
    }
    async fn resize_container_tty(
        &self,
        _host: &Host,
        _container: &str,
        _rows: u16,
        _cols: u16,
    ) -> Result<(), DockerError> {
        Ok(())
    }
    async fn start_debug_sidecar(
        &self,
        _host: &Host,
        _target_container: &str,
        _image: &str,
        _rows: u16,
        _cols: u16,
    ) -> Result<ExecSession, DockerError> {
        Err(DockerError::Invalid(
            "start_debug_sidecar not supported by FakeDockerOps".into(),
        ))
    }
    async fn fetch_recent_logs(
        &self,
        host: &Host,
        name: &str,
        lines: u32,
    ) -> Result<Vec<String>, DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::FetchRecentLogs(
            host.clone(),
            name.into(),
            lines,
        ));
        pop(&mut s.fetch_logs, "fetch_recent_logs")
    }
    async fn open_log_stream(
        &self,
        host: &Host,
        name: &str,
        _tail_lines: u32,
    ) -> Result<mpsc::UnboundedReceiver<LogLine>, DockerError> {
        let mut s = self.lock();
        s.calls
            .push(RecordedCall::OpenLogStream(host.clone(), name.into()));
        let (tx, rx) = mpsc::unbounded_channel();
        if let Some(lines) = s.log_streams.pop_front() {
            for line in lines {
                let _ = tx.send(line);
            }
        }
        Ok(rx)
    }
    async fn run_one_shot(
        &self,
        host: &Host,
        name: &str,
        _body: ContainerCreateBody,
    ) -> Result<OneShotResult, DockerError> {
        let mut s = self.lock();
        s.calls
            .push(RecordedCall::RunOneShot(host.clone(), name.into()));
        pop(&mut s.one_shot, "run_one_shot")
    }
    async fn subscribe_events(
        &self,
        host: &Host,
    ) -> Result<mpsc::UnboundedReceiver<DockerEvent>, DockerError> {
        let mut s = self.lock();
        s.calls.push(RecordedCall::SubscribeEvents(host.clone()));
        let (tx, rx) = mpsc::unbounded_channel();
        if let Some(events) = s.event_streams.pop_front() {
            for e in events {
                let _ = tx.send(e);
            }
        }
        Ok(rx)
    }
}
