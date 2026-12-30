export declare function isSupported(): boolean;
export declare class PyOutreachPush {
  constructor(options: { url: string; getToken: () => Promise<string>; serviceWorker?: string });
  /** Ask permission and register this browser. Call from a click. */
  enable(): Promise<boolean>;
  /** Stop on this browser. Call on sign-out. */
  disable(): Promise<void>;
}
export interface ChatMessage {
  id: string;
  from: "us" | "you";
  text: string;
  /** Buttons or a link, as they were written; otherwise empty. */
  content: Record<string, unknown>;
  at: string;
}
export declare class PyOutreachChat {
  constructor(options: {
    url: string;
    account: string;
    getToken?: () => Promise<string | null>;
    onMessage: (message: ChatMessage) => void;
    seconds?: number;
  });
  /** Send a message. It arrives once, also when it had to be tried again. */
  send(text: string): Promise<void>;
  /** Look for new messages once. */
  look(): Promise<void>;
  /** Show what was said, and then what comes, until stop(). */
  start(): Promise<void>;
  stop(): void;
  /** Call when somebody signs in or out. */
  forget(): void;
}
