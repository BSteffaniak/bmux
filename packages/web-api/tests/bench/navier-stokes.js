// NavierStokes: a 2D fluid solver (Jos Stam's stable fluids: diffuse,
// advect, project with Gauss-Seidel relaxation) on plain number arrays, in
// the style of Octane's navier-stokes, written for this harness. Floating
// point array kernels with integer index arithmetic.
(function () {
  function FluidField(width, height) {
    var size = (width + 2) * (height + 2);
    var rowSize = width + 2;
    var iterations = 10;
    var dens = new Array(size), densPrev = new Array(size);
    var u = new Array(size), uPrev = new Array(size);
    var v = new Array(size), vPrev = new Array(size);
    for (var i = 0; i < size; i++) dens[i] = densPrev[i] = u[i] = uPrev[i] = v[i] = vPrev[i] = 0;

    function addFields(x, s, dt) {
      for (var i = 0; i < size; i++) x[i] += dt * s[i];
    }
    function setBnd(b, x) {
      if (b === 1) {
        for (var i = 1; i <= width; i++) {
          x[i] = x[i + rowSize];
          x[i + (height + 1) * rowSize] = x[i + height * rowSize];
        }
        for (var j = 1; j <= height; j++) {
          x[j * rowSize] = -x[1 + j * rowSize];
          x[(width + 1) + j * rowSize] = -x[width + j * rowSize];
        }
      } else if (b === 2) {
        for (var i = 1; i <= width; i++) {
          x[i] = -x[i + rowSize];
          x[i + (height + 1) * rowSize] = -x[i + height * rowSize];
        }
        for (var j = 1; j <= height; j++) {
          x[j * rowSize] = x[1 + j * rowSize];
          x[(width + 1) + j * rowSize] = x[width + j * rowSize];
        }
      } else {
        for (var i = 1; i <= width; i++) {
          x[i] = x[i + rowSize];
          x[i + (height + 1) * rowSize] = x[i + height * rowSize];
        }
        for (var j = 1; j <= height; j++) {
          x[j * rowSize] = x[1 + j * rowSize];
          x[(width + 1) + j * rowSize] = x[width + j * rowSize];
        }
      }
      var maxEdge = (height + 1) * rowSize;
      x[0] = 0.5 * (x[1] + x[rowSize]);
      x[maxEdge] = 0.5 * (x[1 + maxEdge] + x[height * rowSize]);
      x[width + 1] = 0.5 * (x[width] + x[(width + 1) + rowSize]);
      x[(width + 1) + maxEdge] = 0.5 * (x[width + maxEdge] + x[(width + 1) + height * rowSize]);
    }
    function linSolve(b, x, x0, a, c) {
      if (a === 0 && c === 1) {
        for (var j = 1; j <= height; j++) {
          var currentRow = j * rowSize;
          ++currentRow;
          for (var i = 0; i < width; i++) {
            x[currentRow] = x0[currentRow];
            ++currentRow;
          }
        }
        setBnd(b, x);
      } else {
        var invC = 1 / c;
        for (var k = 0; k < iterations; k++) {
          for (var j = 1; j <= height; j++) {
            var lastRow = (j - 1) * rowSize;
            var currentRow = j * rowSize;
            var nextRow = (j + 1) * rowSize;
            var lastX = x[currentRow];
            ++currentRow;
            for (var i = 1; i <= width; i++) {
              lastX = x[currentRow] = (x0[currentRow] + a * (lastX + x[++currentRow] + x[++lastRow] + x[++nextRow])) * invC;
            }
          }
          setBnd(b, x);
        }
      }
    }
    function diffuse(b, x, x0, dt) {
      linSolve(b, x, x0, 0, 1);
    }
    function linSolve2(x, x0, y, y0, a, c) {
      linSolve(1, x, x0, a, c);
      linSolve(2, y, y0, a, c);
    }
    function diffuse2(x, x0, y, y0, dt) {
      linSolve2(x, x0, y, y0, 0, 1);
    }
    function advect(b, d, d0, u, v, dt) {
      var wdt0 = dt * width, hdt0 = dt * height;
      var wp5 = width + 0.5, hp5 = height + 0.5;
      for (var j = 1; j <= height; j++) {
        var pos = j * rowSize;
        for (var i = 1; i <= width; i++) {
          var x = i - wdt0 * u[++pos];
          var y = j - hdt0 * v[pos];
          if (x < 0.5) x = 0.5; else if (x > wp5) x = wp5;
          var i0 = x | 0, i1 = i0 + 1;
          if (y < 0.5) y = 0.5; else if (y > hp5) y = hp5;
          var j0 = y | 0, j1 = j0 + 1;
          var s1 = x - i0, s0 = 1 - s1, t1 = y - j0, t0 = 1 - t1;
          var row1 = j0 * rowSize, row2 = j1 * rowSize;
          d[pos] = s0 * (t0 * d0[i0 + row1] + t1 * d0[i0 + row2]) + s1 * (t0 * d0[i1 + row1] + t1 * d0[i1 + row2]);
        }
      }
      setBnd(b, d);
    }
    function project(u, v, p, div) {
      var h = -0.5 / Math.sqrt(width * height);
      for (var j = 1; j <= height; j++) {
        var row = j * rowSize, previousRow = (j - 1) * rowSize, prevValue = row - 1;
        var currentRow = row, nextValue = row + 1, nextRow = (j + 1) * rowSize;
        for (var i = 1; i <= width; i++) {
          div[++currentRow] = h * (u[++nextValue] - u[++prevValue] + v[++nextRow] - v[++previousRow]);
          p[currentRow] = 0;
        }
      }
      setBnd(0, div);
      setBnd(0, p);
      linSolve(0, p, div, 1, 4);
      var wScale = 0.5 * width, hScale = 0.5 * height;
      for (var j = 1; j <= height; j++) {
        var prevPos = j * rowSize - 1, currentPos = j * rowSize, nextPos = j * rowSize + 1;
        var prevRow = (j - 1) * rowSize, currentRow = j * rowSize, nextRow = (j + 1) * rowSize;
        for (var i = 1; i <= width; i++) {
          u[++currentPos] -= wScale * (p[++nextPos] - p[++prevPos]);
          v[currentPos] -= hScale * (p[++nextRow] - p[++prevRow]);
        }
      }
      setBnd(1, u);
      setBnd(2, v);
    }
    function densStep(x, x0, u, v, dt) {
      addFields(x, x0, dt);
      diffuse(0, x0, x, dt);
      advect(0, x, x0, u, v, dt);
    }
    function velStep(u, v, u0, v0, dt) {
      addFields(u, u0, dt);
      addFields(v, v0, dt);
      var temp = u0; u0 = u; u = temp;
      temp = v0; v0 = v; v = temp;
      diffuse2(u, u0, v, v0, dt);
      project(u, v, u0, v0);
      temp = u0; u0 = u; u = temp;
      temp = v0; v0 = v; v = temp;
      advect(1, u, u0, u0, v0, dt);
      advect(2, v, v0, u0, v0, dt);
      project(u, v, u0, v0);
    }
    this.update = function (frame) {
      for (var i = 0; i < size; i++) uPrev[i] = vPrev[i] = densPrev[i] = 0;
      for (var i = 1; i <= width; i++) {
        var at = i + (height >> 1) * rowSize;
        densPrev[at] = 50 + (frame % 7);
        uPrev[at] = (i % 5) - 2;
        vPrev[at] = ((i + frame) % 3) - 1;
      }
      velStep(u, v, uPrev, vPrev, 0.1);
      densStep(dens, densPrev, u, v, 0.1);
    };
    this.checksum = function () {
      var sum = 0;
      for (var i = 0; i < size; i++) sum += dens[i] * ((i % 13) + 1);
      return sum;
    };
  }

  var field = new FluidField(96, 96);
  for (var frame = 0; frame < 30; frame++) field.update(frame);
  return field.checksum().toFixed(6);
})();
