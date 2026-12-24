// A UDP proxy in front of a local relay that loses packets on their way to
// it, in bursts of `meanBurst` on average (a Gilbert model), so a QUIC
// client dialing the proxy loses that share of what it sends.

import { createSocket } from "node:dgram";
import { once } from "node:events";

/// Forwards each client to `127.0.0.1:targetPort` from a socket of its own;
/// the replies come back untouched.
export async function startLossyUdpProxy(targetPort, { lossRate, meanBurst }) {
  const socket = createSocket("udp4");
  const upstreams = new Map();
  const stats = { passed: 0, dropped: 0 };
  const enterLoss = lossRate / (meanBurst * (1 - lossRate));
  let losing = false;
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
    losing = Math.random() < (losing ? 1 - 1 / meanBurst : enterLoss);
    if (losing) {
      stats.dropped += 1;
      return;
    }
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
