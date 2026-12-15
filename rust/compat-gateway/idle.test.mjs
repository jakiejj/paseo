import assert from "node:assert/strict";
import net from "node:net";
import { once } from "node:events";
import test from "node:test";
import { observe, fortnight } from "./idle.mjs";

test("the emergency bridge expires only after two weeks without a client", async (t) => {
  assert.equal(fortnight, 14 * 24 * 60 * 60 * 1000);
  async function listen() {
    const server = net.createServer();
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    t.after(() => server.close());
    return server;
  }
  async function dial(server) {
    const accepted = once(server, "connection");
    const client = net.connect(server.address().port, "127.0.0.1");
    t.after(() => client.destroy());
    await once(client, "connect");
    const [peer] = await accepted;
    return async () => {
      const closed = Promise.all([once(client, "close"), once(peer, "close")]);
      client.end();
      await closed;
    };
  }

  const [direct, rs, control] = await Promise.all([listen(), listen(), listen()]);
  t.mock.timers.enable({ apis: ["setTimeout"] });
  let fired = 0;
  observe(direct.address().port, rs.address().port, fortnight, () => fired++);
  await dial(control);
  const closePhone = await dial(direct);
  t.mock.timers.tick(fortnight);
  assert.equal(fired, 0);
  const closeRelay = await dial(rs);
  await closePhone();
  t.mock.timers.tick(fortnight);
  assert.equal(fired, 0);
  await closeRelay();
  t.mock.timers.tick(fortnight - 1);
  const reconnect = await dial(rs);
  t.mock.timers.tick(fortnight);
  assert.equal(fired, 0);
  await reconnect();
  t.mock.timers.tick(fortnight - 1);
  assert.equal(fired, 0);
  t.mock.timers.tick(1);
  assert.equal(fired, 1);
});
