export function participantLaunchUrl(entitlementId: string) {
  const url = new URL("proctoring://launch");
  url.searchParams.set("entitlement_id", entitlementId);
  return url.toString();
}
