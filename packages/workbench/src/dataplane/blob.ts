/** Read browser-owned bytes in the format required by the receiving transport. */
export function readBlob(blob: Blob, format: "bytes", failure?: string): Promise<Uint8Array<ArrayBuffer>>;
export function readBlob(blob: Blob, format: "base64", failure?: string): Promise<string>;
export function readBlob(blob: Blob, format: "bytes" | "base64", failure?: string): Promise<Uint8Array<ArrayBuffer> | string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    const failed = () => reject(reader.error ?? (failure ? new Error(failure) : null));
    reader.onerror = failed;
    reader.onload = () => {
      const data = reader.result;
      if (data === null) return failed();
      // Inline attachments and feedback carry only the payload of a data URL.
      resolve(typeof data === "string" ? data.slice(data.indexOf(",") + 1) : new Uint8Array(data));
    };
    if (format === "base64") reader.readAsDataURL(blob);
    else reader.readAsArrayBuffer(blob);
  });
}
