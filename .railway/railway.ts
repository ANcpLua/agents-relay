import { defineRailway, github, project, service } from "railway/iac";

export default defineRailway(() =>
  project("Agents Relay", {
    resources: [
      service("agents-relay", {
        source: github("ANcpLua/agents-relay", { branch: "main" }),
        healthcheck: "/health",
        healthcheckTimeout: 30,
      }),
    ],
  }),
);
