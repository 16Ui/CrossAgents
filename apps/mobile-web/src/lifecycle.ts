export function retryDelay(attempt: number, jitter = Math.random()) {
  return Math.round(Math.min(30000, 1000 * 2 ** Math.min(attempt, 5)) * (0.8 + jitter * 0.2));
}
export function wakeAction(sleptMs: number, networkChanged: boolean, healthyStream: boolean) {
  if (networkChanged || !healthyStream || sleptMs >= 60000) return "reconnect";
  return sleptMs >= 3000 ? "probe" : "keep";
}
