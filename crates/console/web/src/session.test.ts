import { afterEach, expect, it, vi } from "vitest";

const { connect } = vi.hoisted(() => ({ connect: vi.fn() }));
vi.mock("@nats-io/nats-core", () => ({
  wsconnect: connect,
  nkeyAuthenticator: () => () => ({}),
}));

import { start } from "./hub";
import { Store } from "./store";

it("marks telemetry disconnected when session validation stops the hub", async () => {
  vi.stubGlobal("window", { location: { protocol: "https:", host: "console.example" } });
  const close = vi.fn(async () => {});
  connect.mockResolvedValue({
    close,
    isClosed: () => true,
    status: async function* () {},
    closed: () => new Promise(() => {}),
  });
  const store = new Store();
  const connected = new Promise<void>((resolve) => {
    const unsubscribe = store.onMeta(() => {
      if (store.meta.connection === "connected") {
        unsubscribe();
        resolve();
      }
    });
  });
  const stop = start({ user: "viewer", seed: "seed", path: "/nats" }, store);
  await connected;
  expect(store.meta.connection).toBe("connected");
  await stop();
  expect(close).toHaveBeenCalledOnce();
  expect(store.meta.connection).toBe("disconnected");
});

afterEach(() => { vi.unstubAllGlobals(); vi.clearAllMocks(); });
