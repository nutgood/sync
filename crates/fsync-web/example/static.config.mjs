// Keep the example code identical across deployments. The static build
// serves the SDK directory verbatim and lets the browser resolve its workers.
export default {
  build: {
    rolldownOptions: {
      external: ["@fsync/browser"],
      output: {paths: {"@fsync/browser": "/assets/index.js"}},
    },
  },
};
