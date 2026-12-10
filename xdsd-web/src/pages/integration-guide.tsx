import { Button } from "@arco-design/web-react";
import { IconCopy, IconRefresh } from "@arco-design/web-react/icon";
import { useCallback, useEffect, useRef, useState } from "react";
import { Link, useParams } from "react-router";

import type { InstanceListResponse } from "#/bindings";
import PageShell from "@/components/PageShell";
import { useI18n } from "@/i18n";
import { API_PREFIX } from "@/infra/env";
import { errorMessage, getJson } from "@/infra/http";

type GuideTab = "envoy" | "rust" | "node";

export default function IntegrationGuidePage() {
  const { nsId = "" } = useParams();
  const { t } = useI18n();
  const [activeTab, setActiveTab] = useState<GuideTab>("envoy");
  const [copyError, setCopyError] = useState<string | null>(null);
  const [instances, setInstances] = useState<InstanceListResponse["instances"] | null>(null);
  const [checkError, setCheckError] = useState<string | null>(null);
  const [checking, setChecking] = useState(false);
  const checkRequest = useRef(0);

  const snippets: Record<GuideTab, string> = {
    envoy: `node:
  id: envoy-01
  cluster: app-gateway

dynamic_resources:
  ads_config:
    api_type: GRPC
    transport_api_version: V3
    grpc_services:
      - envoy_grpc:
          cluster_name: xdsd-control-plane
          initial_metadata:
            - key: x-xdsd-token
              value: "__INJECT_FROM_SECRET_MANAGER__"
  cds_config:
    ads: {}
    resource_api_version: V3
  lds_config:
    ads: {}
    resource_api_version: V3

static_resources:
  clusters:
    - name: xdsd-control-plane
      type: STRICT_DNS
      connect_timeout: 1s
      lb_policy: ROUND_ROBIN
      http2_protocol_options: {}
      load_assignment:
        cluster_name: xdsd-control-plane
        endpoints:
          - lb_endpoints:
              - endpoint:
                  address:
                    socket_address:
                      address: xdsd.example.com
                      port_value: 15000
`,
    rust: `use xdsd::{Client, Registration};

async fn connect() -> Result<(), xdsd::Error> {
    // Reads XDSD_TOKEN or XDSD_TOKEN_FILE from the process environment.
    let client = Client::connect("http://xdsd.example.com:15000").await?;
    let handle = client
        .register(Registration::new("orders", "10.0.0.5:8080"))
        .await?;

    // Keep the handle alive while this process serves traffic.
    let _handle = handle;
    Ok(())
}
`,
    node: `import { Client } from "@xdsd/sdk";

const client = await Client.connect(
  process.env.XDSD_CONTROL_PLANE ?? "http://xdsd.example.com:15000",
);
const handle = await client.register({
  service: "orders",
  endpoint: "10.0.0.5:8080",
});

// Deregister on graceful shutdown; the SDK renews the heartbeat while active.
process.on("SIGTERM", async () => {
  await handle.deregister();
  client.close();
});
`,
  };
  const code = snippets[activeTab];

  const checkRegistration = useCallback(async () => {
    const requestId = ++checkRequest.current;
    setChecking(true);
    setCheckError(null);
    try {
      const payload = await getJson<InstanceListResponse>(
        `${API_PREFIX}/namespaces/${nsId}/instances`,
      );
      if (requestId === checkRequest.current) setInstances(payload.instances);
    } catch (error) {
      if (requestId === checkRequest.current) {
        setInstances(null);
        setCheckError(errorMessage(error));
      }
    } finally {
      if (requestId === checkRequest.current) setChecking(false);
    }
  }, [nsId]);

  useEffect(() => {
    void checkRegistration();
    return () => {
      checkRequest.current += 1;
    };
  }, [checkRegistration]);

  async function copySnippet() {
    setCopyError(null);
    try {
      await navigator.clipboard.writeText(code);
    } catch (error) {
      setCopyError(errorMessage(error));
    }
  }

  return (
    <PageShell
      title={t("integration.title")}
      description={t("integration.description")}
      actions={
        <Link
          to={`/namespace/${nsId}/overview`}
          className="inline-flex h-6 items-center rounded-tag px-2 text-meta text-ink-2 hover:bg-subtle hover:text-brand"
        >
          {t("integration.back")}
        </Link>
      }
    >
      <section className="rounded-panel border border-line bg-panel p-5 shadow-panel">
        <h2 className="title-section text-ink-1">{t("integration.namespace")}</h2>
        <p className="mt-2 break-all font-mono text-meta text-ink-2">{nsId}</p>
        <p className="mt-3 text-meta text-ink-3">{t("integration.namespaceHint")}</p>
        <Link
          to={`/namespace/${nsId}/access`}
          className="mt-4 inline-flex text-meta font-medium text-brand hover:underline"
        >
          {t("integration.tokenLink")}
        </Link>
      </section>

      <section className="rounded-panel border border-line bg-panel shadow-panel">
        <div className="flex flex-wrap items-center justify-between gap-3 border-b border-line-faint px-5 py-3">
          <div className="flex flex-wrap gap-2" role="tablist" aria-label={t("integration.tabs")}>
            {(["envoy", "rust", "node"] as const).map((tab) => (
              <button
                key={tab}
                type="button"
                role="tab"
                aria-selected={activeTab === tab}
                className={`rounded-tag px-3 py-1.5 text-meta ${
                  activeTab === tab ? "bg-brand-soft text-brand" : "text-ink-2 hover:bg-subtle"
                }`}
                onClick={() => setActiveTab(tab)}
              >
                {t(`integration.tab.${tab}`)}
              </button>
            ))}
          </div>
          <Button size="small" icon={<IconCopy />} onClick={() => void copySnippet()}>
            {t("integration.copy")}
          </Button>
        </div>

        <div className="flex flex-col gap-3 p-5" role="tabpanel">
          <p className="text-meta text-ink-3">{t(`integration.hint.${activeTab}`)}</p>
          <pre className="overflow-x-auto rounded-control bg-subtle p-4 text-micro text-ink-1">
            <code>{code}</code>
          </pre>
          {copyError ? (
            <p role="alert" className="text-meta text-danger">
              {copyError}
            </p>
          ) : null}
          <p className="text-meta text-ink-3">{t("integration.secretWarning")}</p>
        </div>
      </section>

      <section className="rounded-panel border border-line bg-panel p-5 shadow-panel">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div>
            <h2 className="title-section text-ink-1">{t("integration.verify.title")}</h2>
            <p className="mt-1 text-meta text-ink-3">{t("integration.verify.limits")}</p>
          </div>
          <Button
            size="small"
            icon={<IconRefresh />}
            loading={checking}
            onClick={() => void checkRegistration()}
          >
            {t("integration.verify.refresh")}
          </Button>
        </div>
        {checking ? (
          <p className="mt-3 text-meta text-ink-3">{t("common.loading")}</p>
        ) : checkError ? (
          <p role="alert" className="mt-3 text-meta text-danger">
            {t("integration.verify.error", { error: checkError })}
          </p>
        ) : instances?.length ? (
          <div className="mt-3 rounded-control bg-ok-soft px-3 py-2 text-meta text-ink-1">
            <p className="font-medium">
              {t("integration.verify.online", { count: instances.length })}
            </p>
            <p className="mt-1 text-ink-2">
              {Array.from(new Set(instances.map((instance) => instance.service))).join(", ")}
            </p>
          </div>
        ) : instances ? (
          <p className="mt-3 rounded-control bg-subtle px-3 py-2 text-meta text-ink-2">
            {t("integration.verify.empty")}
          </p>
        ) : null}
        <ol className="mt-3 list-decimal space-y-2 pl-5 text-meta text-ink-2">
          <li>{t("integration.verify.token")}</li>
          <li>{t("integration.verify.endpoint")}</li>
          <li>{t("integration.verify.registry")}</li>
        </ol>
        <Link
          to={`/namespace/${nsId}/services`}
          className="mt-3 inline-flex text-meta font-medium text-brand hover:underline"
        >
          {t("integration.servicesLink")}
        </Link>
        <p className="mt-3 text-meta text-ink-3">{t("integration.verify.envoyHint")}</p>
      </section>
    </PageShell>
  );
}
