const { Worker } = require("worker_threads"); new Worker(`${__dirname}/plain.js`);
