declare global {
  namespace App {
    interface Locals {
      /** Better Auth user if the browser has a session; pages also admit the entrance identity of the request (hooks.server.ts). */
      user: { id: string; email: string; name: string } | null;
      /** When the session was created (Unix ms): sign-in freshness for linking and mailbox keys. */
      sessionCreatedAt?: number | null;
    }
  }
}

export {};
