export declare function isSupported(): boolean;
export declare class PyOutreachPush {
  constructor(options: { url: string; getToken: () => Promise<string>; serviceWorker?: string });
  /** Ask permission and register this browser. Call from a click. */
  enable(): Promise<boolean>;
  /** Stop on this browser. Call on sign-out. */
  disable(): Promise<void>;
}
