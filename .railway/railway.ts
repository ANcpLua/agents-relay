import { defineRailway, project, service, volume } from "railway/iac";
// This repository manages only its own resources in the environment. Other
// repositories export their own partial name.
// See https://docs.railway.com/infrastructure-as-code#multi-repo-projects
export const partial = "agents-relay";
export default defineRailway(() => {
  // The mail store of agent mail v2 (docs/specs/agent-mail-v2.md): hosted inboxes, mail pending
  // for the Mac, keys and the last roster. One replica only: Railway runs no replicas with volumes.
  const relayVolume = volume("relay-volume", {
    alerts: { usage: { "80": {}, "95": {} } },
    allowOnlineResize: true,
    region: "europe-west4-drams3a",
    sizeMB: 5000,
  });
  const agentsRelay = service("agents-relay", {
    // Railway builds the Dockerfile at the repository root without a builder setting.
    build: { buildEnvironment: "V3" },
    healthcheck: "/health",
    healthcheckTimeout: 30,
    replicas: { "europe-west4-drams3a": 1 },
    domains: ["agents.otel.cc"],
    volumeMounts: { "/data": relayVolume },
  });

  return project("agents-relay", {
    variables: { managed: false },
    resources: [agentsRelay, relayVolume],
  });
});
