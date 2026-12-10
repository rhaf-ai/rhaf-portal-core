use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use pingora_core::server::{RunArgs, ShutdownSignal, ShutdownSignalWatch};
use praxis_core::PingoraServerRuntime;
use praxis_core::config::Config;
use praxis_protocol::ListenerPipelines;
use praxis_protocol::Protocol as _;
use praxis_protocol::http::PingoraHttp;
use rhaf_portal_core::lifecycle::Lifecycle;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::Mutex;
use wanaku_infra::credentials::{CredentialAuditSink, CredentialBroker};

use rhaf_portal_core::reconnect::Reconnect;

pub struct Services {
    pub management: crate::management::ManagementService,
    pub listener: std::net::TcpListener,
    pub lifecycle: Lifecycle,
    pub broker: Arc<CredentialBroker>,
    pub audit_sink: Arc<dyn CredentialAuditSink>,
}

pub fn run(pipeline: &Config, pipelines: ListenerPipelines, services: Services) -> Result<()> {
    let (run_args, _signal_runtime) = ShutdownSignals::register()?;
    let registry = services.lifecycle.registry().clone();
    let mut server = PingoraServerRuntime::new(pipeline);
    let _cert_shutdowns = Box::new(PingoraHttp)
        .register(&mut server, pipeline, &pipelines)
        .context("cannot register MCP listener")?;
    register_background_services(&services, &mut server);
    let management =
        crate::listeners::BoundManagement::new(services.listener, services.management)?;
    server.server_mut().add_service(management);
    server.run_with_args(run_args);
    registry
        .flush_persistence(Duration::from_secs(10))
        .map_err(|_| anyhow::anyhow!("registry shutdown flush failed"))?;
    drop(pipelines);
    Ok(())
}

fn register_background_services(services: &Services, server: &mut PingoraServerRuntime) {
    let persistence = wanaku_server::management::registry_persistence_service(
        services.lifecycle.registry().clone(),
    );
    let persistence = pingora_core::services::background::GenBackgroundService::new(
        "rhaf-registry-persistence".to_owned(),
        persistence,
    );
    server.server_mut().add_service(persistence);
    if let Some(interval) = wanaku_types::config::ENV.forward_healthcheck_interval {
        let reconnect = Arc::new(Reconnect {
            lifecycle: services.lifecycle.clone(),
            broker: Arc::clone(&services.broker),
            audit_sink: Arc::clone(&services.audit_sink),
            interval,
        });
        let reconnect = pingora_core::services::background::GenBackgroundService::new(
            "rhaf-forward-reconnect".to_owned(),
            reconnect,
        );
        server.server_mut().add_service(reconnect);
    }
}

struct ShutdownSignals(Mutex<UnixSignals>);

struct UnixSignals {
    quit: Signal,
    terminate: Signal,
    interrupt: Signal,
}

impl ShutdownSignals {
    fn register() -> Result<(RunArgs, tokio::runtime::Runtime)> {
        // Pingora starts its listeners before polling the shutdown watcher.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .context("cannot create shutdown signal runtime")?;
        let signals = {
            let _runtime = runtime.enter();
            UnixSignals::register().context("cannot register shutdown signals")?
        };
        let args = RunArgs {
            shutdown_signal: Box::new(Self(Mutex::new(signals))),
        };
        Ok((args, runtime))
    }
}

impl UnixSignals {
    fn register() -> std::io::Result<Self> {
        Ok(Self {
            quit: signal(SignalKind::quit())?,
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }
}

#[async_trait::async_trait]
impl ShutdownSignalWatch for ShutdownSignals {
    async fn recv(&self) -> ShutdownSignal {
        let mut signals = self.0.lock().await;
        let UnixSignals {
            quit,
            terminate,
            interrupt,
        } = &mut *signals;
        tokio::select! {
            _ = quit.recv() => ShutdownSignal::GracefulUpgrade,
            _ = terminate.recv() => ShutdownSignal::GracefulTerminate,
            _ = interrupt.recv() => ShutdownSignal::FastShutdown,
        }
    }
}
