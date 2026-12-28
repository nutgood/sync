import type { ServerAccess, ServerSharing } from "./types";

export const accessLabel = {off:"Off", reader:"Can view", writer:"Can edit"};

export function paused({access, limit}: Pick<ServerSharing, "access" | "limit">) {
  return access !== "off" && (limit === "off" || (access === "writer" && limit === "reader"));
}

export function audienceLabel(sharing: Pick<ServerSharing, "access" | "limit">) {
  return paused(sharing) ? "Paused" : accessLabel[sharing.access];
}

export const limitLabel:Record<ServerAccess, string> = {
  off:"Don’t allow server sharing",
  reader:"Allow viewing",
  writer:"Allow viewing and editing",
};
