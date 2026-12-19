import { expect, test } from "vitest";
import { buildEtTunnelArgs, parseEtTransportUri } from "./et-transport.js";
import { isLocalHostTarget, parseHostTarget } from "./host-target.js";

test.each([
  ["127.0.0.1:6767", "tcp://127.0.0.1:6767"],
  ["4321", "tcp://127.0.0.1:4321"],
  ["[::1]:4321", "tcp://[::1]:4321"],
  ["unix:///tmp/paseo.sock", "unix:///tmp/paseo.sock"],
  ["pipe://\\\\.\\pipe\\paseo", "pipe://\\\\.\\pipe\\paseo"],
  ["wss://example.com/custom?token=secret", "wss://example.com"],
  ["tcp://example.com:6767?password=secret", "tcp://example.com:6767"],
])(
  "the shared connector accepts %s and exposes only safe display text",
  (connection, description) => {
    expect(parseHostTarget(connection).description).toBe(description);
  },
);
test("SSH daemon credentials are separate from SSH authentication and excluded from display text", () => {
  expect(parseHostTarget("ssh://deploy@build-box:2222?daemonPort=7777&password=secret")).toEqual({
    kind: "ssh",
    ssh: { host: "deploy@build-box", sshPort: 2222, daemonPort: 7777 },
    password: "secret",
    description: "ssh://build-box:2222 (daemon port 7777)",
  });
});
test("ET separates its three ports and daemon credentials", () => {
  expect(
    parseHostTarget(
      "et://deploy@build-box:2023?sshPort=2222&daemonPort=7777&password=%20secret%20",
    ),
  ).toEqual({
    kind: "et",
    et: { host: "deploy@build-box", etPort: 2023, sshPort: 2222, daemonPort: 7777 },
    password: " secret ",
    description: "et://build-box:2023 (daemon port 7777)",
  });
});
test("ET accepts aliases and canonicalizes IPv6 targets with default ports", () => {
  expect(parseHostTarget("et://Build_box")).toEqual({
    kind: "et",
    et: { host: "Build_box", etPort: 2022, daemonPort: 6767 },
    description: "et://Build_box:2022 (daemon port 6767)",
  });
  expect(parseHostTarget("et://[2001:0db8::1]/")).toEqual({
    kind: "et",
    et: { host: "2001:db8::1", etPort: 2022, daemonPort: 6767 },
    description: "et://[2001:db8::1]:2022 (daemon port 6767)",
  });
});
test.each([
  "et://",
  "et://-host",
  "et://user@-host",
  "et://-user@host",
  "et://user%40other@host",
  "et://user%24value@host",
  "et://user:SECRET@host",
  "et://user:@host",
  "et://host:",
  "et://host:0",
  "et://host:65536",
  "et://host?sshPort=65536",
  "et://host?sshPort=22&sshPort=22",
  "et://host?daemonPort=0",
  "et://host?daemonPort=0x1a6f",
  "et://host?daemonPort=6767&daemonPort=6767",
  "et://host?password=SECRET&password=SECRET",
  "et://host?unknown=SECRET",
  "et://host#",
  "et://host#SECRET",
  "et://ho\tst",
  "et://host/path",
  "et://host/path/../",
])("rejects malformed ET target %j", (connection) => {
  expect(() => parseHostTarget(connection)).toThrow(/^Invalid host connection\./);
});
test("ET launches a single stdio forward with separate SSH bootstrap settings", () => {
  expect(
    buildEtTunnelArgs(
      parseEtTransportUri("et://deploy@[2001:db8::1]:2023?sshPort=2222&daemonPort=7777"),
    ),
  ).toEqual([
    "--no-persist",
    "--disconnect-timeout",
    "1",
    "--port",
    "2023",
    "-N",
    "-o",
    "BatchMode=yes",
    "-o",
    "ClearAllForwardings=yes",
    "-o",
    "ForwardAgent=no",
    "-o",
    "ControlMaster=no",
    "-o",
    "ControlPath=none",
    "-o",
    "ControlPersist=no",
    "--ssh-option",
    "ConnectTimeout=10",
    "--ssh-option",
    "ClearAllForwardings=yes",
    "--ssh-option",
    "ForwardAgent=no",
    "--ssh-option",
    "ControlPath=none",
    "--ssh-option",
    "RemoteCommand=none",
    "-p",
    "2222",
    "-W",
    "127.0.0.1:7777",
    "deploy@2001:db8::1",
  ]);
  expect(buildEtTunnelArgs(parseEtTransportUri("et://alias"))).not.toContain("-p");
});
test.each(["-option", "u@-option", "u@host:22", "u@one@host", "u`id`@host"])(
  "ET rejects an unsafe subprocess destination %j",
  (host) => {
    expect(() => buildEtTunnelArgs({ host, etPort: 2022, daemonPort: 6767 })).toThrow();
  },
);
test.each([
  "",
  "ssh://-bad",
  "ssh://user:secret@host",
  "ssh://host?unknown=secret",
  "unix://",
  "tcp://host:0",
  "C:\\Users\\socket",
  "alice:example-secret@localhost:6767",
  "not-a-scheme://localhost:6767",
  "localhost/path:6767",
  "localhost?password=example-secret:6767",
  "localhost#example-secret:6767",
  "tcp://localhost/path:6767",
  "relay://alice:example-secret@localhost:6767/server?key=private",
])("invalid target syntax is rejected without echoing %s", (connection) => {
  expect(() => parseHostTarget(connection)).toThrow("Invalid host connection");
});

test("SSH aliases and DNS names retain their connection semantics", () => {
  expect(parseHostTarget("build-box.example.:6767").description).toBe(
    "tcp://build-box.example.:6767",
  );
  expect(parseHostTarget("ssh://deploy@my_ssh-alias")).toMatchObject({
    kind: "ssh",
    ssh: { host: "deploy@my_ssh-alias" },
  });
});

test("encoded SSH usernames cannot leak into the target description", () => {
  expect(parseHostTarget("ssh://alice%3Aexample-secret@my-alias").description).toBe(
    "ssh://my-alias (daemon port 6767)",
  );
});

test("pairing offers cannot publish a credential-bearing or malformed relay authority", () => {
  for (const endpoint of [
    "alice:example-secret@localhost:6767",
    "localhost/path:6767",
    "localhost?token=example-secret:6767",
  ]) {
    const offer = {
      v: 2,
      serverId: "srv_test",
      daemonPublicKeyB64: "private-key",
      relay: { endpoint, useTls: false },
    };
    const url = `https://app.paseo.sh/#offer=${Buffer.from(JSON.stringify(offer)).toString("base64url")}`;
    expect(() => parseHostTarget(url)).toThrow("Invalid host connection");
  }
});

test("only targets whose bytes never leave this machine are local", () => {
  const local = (input: string) => isLocalHostTarget(parseHostTarget(input));
  expect(local("127.0.0.1:6767")).toBe(true);
  expect(local("6767")).toBe(true);
  expect(local("localhost:6767")).toBe(true);
  expect(local("ws://[::1]:6767/ws")).toBe(true);
  expect(local("unix:///tmp/paseo.sock")).toBe(true);
  expect(local("pipe://paseo")).toBe(true);
  expect(local("192.168.1.12:6767")).toBe(false);
  expect(local("wss://devbox.example.com/ws")).toBe(false);
  // The SSH tunnel endpoint is loopback, but the bytes cross the SSH connection.
  expect(local("ssh://devbox.example.com")).toBe(false);
  // A relay on this machine still forwards to a daemon that may be anywhere.
  const offer = {
    v: 2,
    serverId: "srv_local_relay",
    daemonPublicKeyB64: "a".repeat(44),
    relay: { endpoint: "127.0.0.1:8787" },
  };
  expect(
    local(
      `https://app.paseo.sh/#offer=${Buffer.from(JSON.stringify(offer)).toString("base64url")}`,
    ),
  ).toBe(false);
});

function requireSocketTarget(target: ReturnType<typeof parseHostTarget>) {
  if (target.kind !== "socket") {
    throw new Error(`Expected socket target, got ${target.kind}`);
  }
  return target;
}

test("v3 offers and relay://?route= URIs dial routeId while keeping HostTarget.description free of routeId", () => {
  const routeId = "rt-2nrmx77olntinarpfhkhs7win5pheswrd3tjcup6foc3uqkiz4dq";
  const v3Offer = {
    v: 3,
    serverId: "srv_host",
    daemonPublicKeyB64: "pk_test",
    relay: { endpoint: "relay.paseo.sh:443", useTls: true, routeId },
    minimumSecurityMode: "protected",
  };
  const offerUrl = `https://app.paseo.sh/#offer=${Buffer.from(JSON.stringify(v3Offer)).toString("base64url")}`;
  const offerTarget = requireSocketTarget(parseHostTarget(offerUrl));
  expect(offerTarget).toMatchObject({
    kind: "socket",
    offer: v3Offer,
    description: "relay://relay.paseo.sh:443/srv_host",
  });
  expect(new URL(offerTarget.url).searchParams.get("serverId")).toBe(routeId);
  expect(offerTarget.description).not.toContain(routeId);

  const relayUri = `relay://relay.paseo.sh:443/srv_host?key=pk_test&route=${routeId}&ssl=true&security=protected`;
  const uriTarget = requireSocketTarget(parseHostTarget(relayUri));
  expect(uriTarget).toMatchObject({
    kind: "socket",
    offer: v3Offer,
    description: "relay://relay.paseo.sh:443/srv_host",
  });
  expect(new URL(uriTarget.url).searchParams.get("serverId")).toBe(routeId);
  expect(uriTarget.description).not.toContain(routeId);
});

test("keeps HostTarget.description completely free of invite on tcp://, relay://, and #offer=", () => {
  const invite = "inv_secret_abc";
  const tcpTarget = requireSocketTarget(
    parseHostTarget(`tcp://example.com:6767?ssl=true&invite=${invite}`),
  );
  expect(tcpTarget.invite).toBe(invite);
  expect(tcpTarget.description).toBe("tcp://example.com:6767");
  expect(tcpTarget.description).not.toContain(invite);

  const relayUri = `relay://relay.paseo.sh:443/srv_host?key=pk_test&ssl=true&invite=${invite}`;
  const relayTarget = requireSocketTarget(parseHostTarget(relayUri));
  expect(relayTarget.invite).toBe(invite);
  expect(relayTarget.description).toBe("relay://relay.paseo.sh:443/srv_host");
  expect(relayTarget.description).not.toContain(invite);

  const offer = {
    v: 3,
    serverId: "srv_host",
    daemonPublicKeyB64: "pk_test",
    relay: {
      endpoint: "relay.paseo.sh:443",
      useTls: true,
      routeId: "rt-2nrmx77olntinarpfhkhs7win5pheswrd3tjcup6foc3uqkiz4dq",
    },
    invite,
  };
  const offerUrl = `https://app.paseo.sh/#offer=${Buffer.from(JSON.stringify(offer)).toString("base64url")}`;
  const offerTarget = requireSocketTarget(parseHostTarget(offerUrl));
  expect(offerTarget.invite).toBe(invite);
  expect(offerTarget.description).toBe("relay://relay.paseo.sh:443/srv_host");
  expect(offerTarget.description).not.toContain(invite);
});
