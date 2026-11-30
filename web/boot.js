const status = document.getElementById("boot");
try {
  const { default: init } = await import("./chat.js");
  await init();
  status.remove();
} catch (error) {
  status.textContent = "Could not start the Ely workbench. Use a current browser with WebAssembly and hardware acceleration, then reload.";
  console.error(error);
}
