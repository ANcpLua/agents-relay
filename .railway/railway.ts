import { defineRailway, project, service } from "railway/iac";
// This repository manages only its own resources in the environment. Other
// repositories export their own partial name.
// See https://docs.railway.com/infrastructure-as-code#multi-repo-projects
export const partial = "agents-relay";
export default defineRailway(() => {
  const agentsRelay = service("agents-relay", {
    // Railway builds the Dockerfile at the repository root without a builder setting.
    build: { buildEnvironment: "V3" },
    healthcheck: "/health",
    healthcheckTimeout: 30,
    replicas: { "europe-west4-drams3a": 1 },
    domains: ["agents.otel.cc"],
  });

  return project("agents-relay", {
    variables: { managed: false },
    resources: [agentsRelay],
  });
});
