# Tensor and parallel examples

Run the CPU examples from the repository root with `avocet test <file>`:

| File                                 | Features shown                                                                            |
| ------------------------------------ | ----------------------------------------------------------------------------------------- |
| [par_pipeline.avo](par_pipeline.avo) | `std.par.map`, `zip_map`, and `reduce` composed into a numeric pipeline                   |
| [fused.avo](fused.avo)               | Parallel list transforms feeding a tensor, suitable for `--lower-linalg` fusion           |
| [broadcast.avo](broadcast.avo)       | Trailing-axis broadcasting for tensor addition                                            |
| [matmul.avo](matmul.avo)             | Vector/matrix products, broadcasting, supported types, empty dimensions, and shape errors |
| [batch_matmul.avo](batch_matmul.avo) | Broadcasting batch axes across multidimensional matrix products                           |
| [gpu_par.avo](gpu_par.avo)           | GPU-capable parallel maps and reductions with CPU fallback                                |
| [cuda_dlpack.avo](cuda_dlpack.avo)   | Explicit CUDA placement and multidimensional DLPack handoff; requires CUDA                |
| [torch.avo](torch.avo)               | CPU PyTorch DLPack exchange; requires Python with PyTorch and `AVOCET_PYTHON`             |

For GPU execution, set `AVOCET_BACKEND=cuda` and use `avocet run --strict-gpu` so the command reports an error instead of silently falling back when no compatible device is available. See the [tensor API guide](../../stdlib/std/tensor.md) for device and DLPack semantics.
