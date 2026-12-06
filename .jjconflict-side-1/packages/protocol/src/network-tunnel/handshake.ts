import { z } from "zod";

// The handshake a network tunnel WebSocket opens with. It lives outside messages.ts so a process
// that only opens tunnels (the desktop main process) does not build every session message schema.

export const WSTunnelHelloMessageSchema = z.object({
  type: z.literal("tunnel_hello"),
  ticket: z.string().min(1),
});

export const WSTunnelReadyMessageSchema = z.object({
  type: z.literal("tunnel_ready"),
  maxFramePayloadBytes: z.number().int().positive(),
  initialStreamWindowBytes: z.number().int().positive(),
  initialConnectionWindowBytes: z.number().int().positive(),
});

export const WSTunnelErrorMessageSchema = z.object({
  type: z.literal("tunnel_error"),
  code: z.string().min(1),
  message: z.string(),
});

export const WSTunnelHandshakeResponseSchema = z.discriminatedUnion("type", [
  WSTunnelReadyMessageSchema,
  WSTunnelErrorMessageSchema,
]);

export type WSTunnelHelloMessage = z.infer<typeof WSTunnelHelloMessageSchema>;
export type WSTunnelReadyMessage = z.infer<typeof WSTunnelReadyMessageSchema>;
export type WSTunnelErrorMessage = z.infer<typeof WSTunnelErrorMessageSchema>;
export type WSTunnelHandshakeResponse = z.infer<typeof WSTunnelHandshakeResponseSchema>;
