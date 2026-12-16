// The encoder's elementwise passes, compiled at run time by NVRTC (forward_cuda.rs).
// All matrices are row-major; `rows` are packed tokens, one sequence after another.
typedef unsigned int u32;

// Block width of every elementwise pass; the launch geometry in forward_cuda.rs matches it.
#define EACH(i, n) \
  u32 i = blockIdx.x * blockDim.x + threadIdx.x; \
  if (i >= (n)) return

// out[r][d] = table[ids[r]][d] + shift[d]
extern "C" __global__ void embed(float* out, const float* table, const float* shift, const u32* ids, u32 dim, u32 n) {
  EACH(i, n);
  u32 d = i % dim;
  out[i] = table[(size_t)ids[i / dim] * dim + d] + shift[d];
}

// x = LayerNorm(x + y) with learned scale and bias; y may be null. One block per row:
// each thread owns every blockDim.x-th column, the moments meet in shared memory.
extern "C" __global__ void add_norm(float* x, const float* y, const float* w, const float* b, float eps, u32 dim) {
  __shared__ float part[128];
  float* row = x + (size_t)blockIdx.x * dim;
  const float* add = y ? y + (size_t)blockIdx.x * dim : 0;
  u32 t = threadIdx.x, width = blockDim.x;
  float sum = 0.0f;
  for (u32 d = t; d < dim; d += width) {
    if (add) row[d] += add[d];
    sum += row[d];
  }
  part[t] = sum;
  __syncthreads();
  for (u32 half = width / 2; half > 0; half /= 2) {
    if (t < half) part[t] += part[t + half];
    __syncthreads();
  }
  float mean = part[0] / dim;
  __syncthreads();
  float spread = 0.0f;
  for (u32 d = t; d < dim; d += width) {
    float diff = row[d] - mean;
    spread += diff * diff;
  }
  part[t] = spread;
  __syncthreads();
  for (u32 half = width / 2; half > 0; half /= 2) {
    if (t < half) part[t] += part[t + half];
    __syncthreads();
  }
  float inv = 1.0f / sqrtf(part[0] / dim + eps);
  for (u32 d = t; d < dim; d += width) row[d] = (row[d] - mean) * inv * w[d] + b[d];
}

// Split packed qkv rows into [sequence][head][position][component], padded with zeros to
// `longest`, with the rotary rotation applied to q and k at sequence-local positions.
extern "C" __global__ void split_heads(const float* qkv, const u32* starts, const u32* lengths, const float* cosine,
                                       const float* sine, float* q, float* k, float* v, u32 longest, u32 heads,
                                       u32 head_dim, u32 n) {
  EACH(i, n);
  u32 f = i % head_dim, rest = i / head_dim;
  u32 position = rest % longest; rest /= longest;
  u32 h = rest % heads, s = rest / heads;
  if (position >= lengths[s]) {
    q[i] = k[i] = v[i] = 0.0f;
    return;
  }
  u32 dim = heads * head_dim, half = head_dim / 2, pair = f < half ? f : f - half;
  const float* row = qkv + (size_t)(starts[s] + position) * 3 * dim + h * head_dim;
  float c = cosine[position * half + pair], n_ = sine[position * half + pair];
  for (int which = 0; which < 2; which++) {
    const float* src = row + which * dim;
    float a = src[pair], b = src[pair + half];
    (which ? k : q)[i] = f < half ? a * c - b * n_ : b * c + a * n_;
  }
  v[i] = row[2 * dim + f];
}

// Softmax over the first `length` keys of each [sequence][head][query] row; the padded
// keys get weight zero. One block per row.
extern "C" __global__ void softmax(float* scores, const u32* lengths, u32 longest, u32 heads) {
  __shared__ float part[32];
  float* row = scores + (size_t)blockIdx.x * longest;
  u32 query = blockIdx.x % longest, length = lengths[blockIdx.x / longest / heads];
  u32 t = threadIdx.x, width = blockDim.x;
  if (query >= length) {
    for (u32 j = t; j < longest; j += width) row[j] = 0.0f;
    return;
  }
  float top = row[0];  // any key's score is a lower bound of the maximum
  for (u32 j = t; j < length; j += width) top = fmaxf(top, row[j]);
  part[t] = top;
  __syncthreads();
  for (u32 half = width / 2; half > 0; half /= 2) {
    if (t < half) part[t] = fmaxf(part[t], part[t + half]);
    __syncthreads();
  }
  top = part[0];
  __syncthreads();
  float sum = 0.0f;
  for (u32 j = t; j < length; j += width) {
    row[j] = expf(row[j] - top);
    sum += row[j];
  }
  part[t] = sum;
  __syncthreads();
  for (u32 half = width / 2; half > 0; half /= 2) {
    if (t < half) part[t] += part[t + half];
    __syncthreads();
  }
  float inv = 1.0f / part[0];
  for (u32 j = t; j < longest; j += width) row[j] = j < length ? row[j] * inv : 0.0f;
}

// [sequence][head][position][component] back to packed token rows.
extern "C" __global__ void join_heads(const float* heads_out, const u32* starts, const u32* lengths, float* rows,
                                      u32 longest, u32 heads, u32 head_dim, u32 n) {
  EACH(i, n);
  u32 f = i % head_dim, rest = i / head_dim;
  u32 position = rest % longest; rest /= longest;
  u32 h = rest % heads, s = rest / heads;
  if (position < lengths[s]) rows[(size_t)(starts[s] + position) * heads * head_dim + h * head_dim + f] = heads_out[i];
}

// SwiGLU: y *= silu(gate)
extern "C" __global__ void swiglu(float* y, const float* gate, u32 n) {
  EACH(i, n);
  float g = gate[i];
  y[i] *= g / (1.0f + expf(-g));
}

// The first token's row of each sequence.
extern "C" __global__ void first_rows(const float* x, const u32* starts, float* out, u32 dim, u32 n) {
  EACH(i, n);
  out[i] = x[(size_t)starts[i / dim] * dim + i % dim];
}
