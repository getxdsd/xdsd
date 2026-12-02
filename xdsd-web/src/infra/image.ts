/**
 * 头像预处理：裁成正方形并压到固定边长。
 */

/** 落库的头像边长（像素）。界面按固定尺寸展示，再大也是白存。 */
export const AVATAR_SIZE = 256;

/** 编码质量（仅对有损格式生效；PNG 会忽略）。 */
const QUALITY = 0.9;

/** 原图上限：再大的手机原图也够裁了，再往上只是白占内存。 */
const MAX_SOURCE_BYTES = 8 * 1024 * 1024;

export interface SquareImage {
  blob: Blob;
  /** 编码后的真实类型（`image/webp` 不被支持时浏览器会回退到 png） */
  mimeType: string;
  /** 预览用的对象地址；调用方负责在替换/卸载时 `URL.revokeObjectURL` */
  previewUrl: string;
}

function encode(canvas: HTMLCanvasElement, type: string): Promise<Blob | null> {
  return new Promise((resolve) => canvas.toBlob(resolve, type, QUALITY));
}

/**
 * 读文件 → 中心方形裁切 → 缩到 [`AVATAR_SIZE`] → 编码。
 *
 * 抛错只有一种含义：这个文件当图片用不了（类型不认、文件损坏）。调用方据此
 * 给一句人话，不要区分具体原因——用户能做的动作都是「换一张」。
 */
export async function squareAvatar(file: File): Promise<SquareImage> {
  if (file.size > MAX_SOURCE_BYTES) throw new Error("source too large");

  // `createImageBitmap` 直接解码到内存位图，不必先挂进 DOM 再等 onload
  const bitmap = await createImageBitmap(file).catch(() => {
    throw new Error("decode failed");
  });
  try {
    const side = Math.min(bitmap.width, bitmap.height);
    const canvas = document.createElement("canvas");
    canvas.width = AVATAR_SIZE;
    canvas.height = AVATAR_SIZE;
    const context = canvas.getContext("2d");
    if (!context) throw new Error("canvas unavailable");
    // 用平滑缩放：头像缩小幅度大，最近邻会出锯齿
    context.imageSmoothingQuality = "high";
    context.drawImage(
      bitmap,
      (bitmap.width - side) / 2,
      (bitmap.height - side) / 2,
      side,
      side,
      0,
      0,
      AVATAR_SIZE,
      AVATAR_SIZE,
    );

    const blob = (await encode(canvas, "image/webp")) ?? (await encode(canvas, "image/png"));
    if (!blob) throw new Error("encode failed");
    return {
      blob,
      // 用浏览器实际给出的类型，而不是请求的类型：不支持的格式会被静默回退
      mimeType: blob.type || "image/png",
      previewUrl: URL.createObjectURL(blob),
    };
  } finally {
    bitmap.close();
  }
}
