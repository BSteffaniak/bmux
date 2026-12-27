try {
  await import("./main.ts");
} catch (error: any) {
  console.log(error.code, error.message.includes("is no version"));
}
