/** 运行期常量：只有这里可以出现「魔法字符串」。 */

/** 管理面 API 基址。默认同源（内嵌部署）；开发期由 vite proxy 转发，无需改配置。 */
export const API_BASE_URL = import.meta.env.VITE_API_BASE_URL ?? "";

/** 界面偏好（主题等），index.html 的内联脚本也读这个键 */
export const PREFS_KEY = "xdsd.prefs";
export const API_PREFIX = "/api/v1";

export const APP_VERSION = "0.1.0";
