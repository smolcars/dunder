/**
 * Identifier formatting helpers (public keys, payment hashes, attempt ids, channel points).
 *
 * Lists shorten identifiers in the middle so rows remain scannable; detail pages always show
 * them in full.
 */

export function shortenMiddle(value: string, head = 8, tail = 8): string {
  if (value.length <= head + tail + 3) {
    return value;
  }
  return `${value.slice(0, head)}…${value.slice(-tail)}`;
}

/**
 * Shortens a `txid:vout` channel point by keeping the `:vout` suffix intact and shortening
 * the transaction id in the middle.
 */
export function shortenChannelPoint(channelPoint: string, head = 8, tail = 6): string {
  const colonIdx = channelPoint.lastIndexOf(":");
  if (colonIdx <= 0) {
    return shortenMiddle(channelPoint, head, tail);
  }
  const txid = channelPoint.slice(0, colonIdx);
  const vout = channelPoint.slice(colonIdx);
  return `${shortenMiddle(txid, head, tail)}${vout}`;
}
