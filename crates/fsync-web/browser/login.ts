/** Use the result of a Sync identity login or OIDC exchange. Capture
 * Date.now() immediately before the request. The lifetime is in ms.
 * Return null when the grant expires or a new sign-in is required.
 * The enrolled device can still prove its identity during renewal.
 */
export function fromLogin(grant: {token: string; lifetime: number} | null, startedAt: number) {
  // Include network delay in the lifetime. Leave time for the server
  // to receive a session request near the end of that lifetime.
  if (!grant || !Number.isSafeInteger(startedAt) || !Number.isSafeInteger(grant.lifetime) ||
      grant.lifetime <= 0 || typeof grant.token !== "string" || !grant.token) return () => null;
  const expires = startedAt + grant.lifetime - 5_000;
  let token: string | null = Number.isSafeInteger(expires) ? grant.token : null;
  return (fresh: boolean) => {
    if (fresh || Date.now() >= expires) token = null;
    return token;
  };
}
