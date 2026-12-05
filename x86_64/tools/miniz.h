#pragma once
/* Minimal miniz.h shim: only the low-level inflate API is needed. */
#define MINIZ_NO_STDIO
#define MINIZ_NO_TIME
#include "miniz_common.h"
#include "miniz_tinfl.h"
