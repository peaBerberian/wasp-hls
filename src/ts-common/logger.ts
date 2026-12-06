import EventEmitter from "./EventEmitter.ts";
import noop from "./noop.ts";

/**
 * Possible verbosity level for the `WaspHlsPlayer`'s Logger.
 * A lower numberical value means less verbose.
 */
export const enum LoggerLevel {
  None = 0,
  Error = 1,
  Warning = 2,
  Info = 3,
  Debug = 4,
}

/**
 * Define the `Logger`'s console functions.
 * We're here restricting the types that can be logged to limit memory usage
 * when an inspector is displayed on a tested page.
 */
type ConsoleFunction = (
  ...args: Array<boolean | string | number | Error | null | undefined>
) => void;

/** Logger level initially set on `Logger`. */
const DEFAULT_LOG_LEVEL = LoggerLevel.None;

/**
 * Events sent by `Logger` where the keys are the events' name and the values
 * are the corresponding payloads.
 */
interface LoggerEvents {
  onLogLevelChange: LoggerLevel;
}

/**
 * `true` if the current environment has a `performance.timeOrigin` and a
 * `performance.now()`.
 *
 * Each thread's `performance.now()` counts from that thread's own start, so
 * we add `performance.timeOrigin` to get a time the main thread and its
 * workers can compare.
 * When they are not available, we fall back to `Date.now()`, which is shared
 * too but may jump if the system clock changes.
 */
const hasTimeOrigin =
  typeof performance === "object" &&
  performance !== null &&
  typeof performance.now === "function" &&
  typeof performance.timeOrigin === "number";

/**
 * Logger implementation.
 * @class Logger
 */
export class Logger extends EventEmitter<LoggerEvents> {
  public error: ConsoleFunction;
  public warn: ConsoleFunction;
  public info: ConsoleFunction;
  public debug: ConsoleFunction;
  private _currentLevel: LoggerLevel;
  private _timeBase: number;

  /**
   * Create a whole new `Logger`, independent of other `Logger`.
   */
  constructor() {
    super();
    this.error = noop;
    this.warn = noop;
    this.info = noop;
    this.debug = noop;
    this._currentLevel = DEFAULT_LOG_LEVEL;
    // On the main thread, this makes log timestamps match `performance.now()`
    this._timeBase = hasTimeOrigin ? performance.timeOrigin : Date.now();
  }

  /**
   * Update the `Logger`'s verbosity level to the given one.
   * @param {number} level
   */
  public setLevel(level: LoggerLevel): void {
    const actualLevel =
      level < 0 || level > LoggerLevel.Debug ? LoggerLevel.None : level;
    this._currentLevel = actualLevel;

    /* eslint-disable no-console */
    this.error =
      actualLevel >= LoggerLevel.Error
        ? (...args) => console.error(this._formatNow(), ...args)
        : noop;
    this.warn =
      actualLevel >= LoggerLevel.Warning
        ? (...args) => console.warn(this._formatNow(), ...args)
        : noop;
    this.info =
      actualLevel >= LoggerLevel.Info
        ? (...args) => console.info(this._formatNow(), ...args)
        : noop;
    this.debug =
      actualLevel >= LoggerLevel.Debug
        ? (...args) => console.debug(this._formatNow(), ...args)
        : noop;
    /* eslint-enable no-console */

    this.trigger("onLogLevelChange", actualLevel);
  }

  /**
   * Returns the time base log timestamps are relative to, in milliseconds on
   * the clock shared by the main thread and its workers.
   * @returns {number}
   */
  public getTimeBase(): number {
    return this._timeBase;
  }

  /**
   * Update the time base log timestamps are relative to.
   * A worker should call it with the main thread's `getTimeBase()` result.
   * @param {number} timeBase
   */
  public setTimeBase(timeBase: number): void {
    this._timeBase = timeBase;
  }

  /**
   * Returns the `Logger`'s current verbosity level.
   * @returns {number}
   */
  public getLevel(): LoggerLevel {
    return this._currentLevel;
  }

  /**
   * Returns `true` if the currently set level includes logs of the level given
   * in argument.
   * @param {number} logLevel
   * @returns {boolean}
   */
  public hasLevel(logLevel: LoggerLevel): boolean {
    return logLevel <= this._currentLevel;
  }

  /**
   * Returns the current log timestamp, as a string.
   * @returns {string}
   */
  private _formatNow(): string {
    const now = hasTimeOrigin
      ? performance.timeOrigin + performance.now()
      : Date.now();
    return (now - this._timeBase).toFixed(2);
  }
}

const logger = new Logger();
export default logger;
