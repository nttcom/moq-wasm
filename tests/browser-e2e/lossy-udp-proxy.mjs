// A UDP proxy in front of a local relay that loses packets on their way to
// it, in bursts of about `meanBurst` (a Gilbert model) and at most `maxBurst`,
// so a QUIC client dialing the proxy loses that share of what it sends.
// A burst counts packets, not time: without `maxBurst`, a client that only
// retransmits, ever further apart, can lose seconds' worth and give up.

import { createSocket } from "node:dgram";
import { once } from "node:events";

/// Forwards each client to `127.0.0.1:targetPort` from a socket of its own;
/// the replies come back untouched.
export async function startLossyUdpProxy(targetPort, { lossRate, meanBurst, maxBurst }) {
  const socket = createSocket("udp4");
  const upstreams = new Map();
  const stats = { passed: 0, dropped: 0 };
  const enterLoss = lossRate / (meanBurst * (1 - lossRate));
  let lostInARow = 0;
  let closed = false;

  socket.on("message", (message, client) => {
    const key = `${client.address}:${client.port}`;
    let upstream = upstreams.get(key);
    if (!upstream) {
      upstream = createSocket("udp4");
      upstream.on("message", (reply) =>
        socket.send(reply, client.port, client.address),
      );
      upstream.on("error", (error) => {
        console.error(`[lossy-udp-proxy] upstream error: ${error.message}`);
      });
      upstreams.set(key, upstream);
    }
    const lossChance = lostInARow > 0 ? 1 - 1 / meanBurst : enterLoss;
    if (lostInARow < maxBurst && Math.random() < lossChance) {
      lostInARow += 1;
      stats.dropped += 1;
      return;
    }
    lostInARow = 0;
    stats.passed += 1;
    upstream.send(message, targetPort, "127.0.0.1");
  });
  socket.bind(0, "127.0.0.1");
  await once(socket, "listening");

  return {
    port: socket.address().port,
    stats,
    close() {
      if (closed) {
        return;
      }
      closed = true;
      socket.close();
      for (const upstream of upstreams.values()) {
        upstream.close();
      }
      upstreams.clear();
    },
  };
}
