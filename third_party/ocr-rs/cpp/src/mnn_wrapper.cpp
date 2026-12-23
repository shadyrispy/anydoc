#include "mnn_wrapper.h"
#include <MNN/Interpreter.hpp>
#include <MNN/Tensor.hpp>
#include <MNN/MNNDefine.h>

#include <cstring>
#include <cstdlib>
#include <vector>
#include <mutex>
#include <condition_variable>
#include <queue>
#include <string>
#include <memory>
#include <chrono>
#include <cstdio>
#include <atomic>
#include <thread>

#if defined(__linux__)
#include <sched.h>
#endif

namespace MNN
{
    class RuntimeCreator;
    MNN_PUBLIC const RuntimeCreator *MNNGetExtraRuntimeCreator(MNNForwardType type);
}

// C++11 compatible make_unique
template <typename T, typename... Args>
std::unique_ptr<T> make_unique_ptr(Args &&...args)
{
    return std::unique_ptr<T>(new T(std::forward<Args>(args)...));
}

// Global mutex to serialize MNN inference calls
// MNN's internal thread pool has a limit of MNN_THREAD_POOL_MAX_TASKS (default=2)
// This mutex ensures only one inference runs at a time, avoiding thread pool exhaustion
static std::mutex g_mnn_inference_mutex;
// Per-engine opt-out: a run with one worker thread cannot exhaust MNN's
// process-wide thread pool, and its own mutex already serializes that engine.
// Row-parallel recognition builds one such engine per line worker; detection
// and multi-threaded engines keep the global lock. The environment variable is
// kept for A/B experiments only.
static bool skip_global_inference_lock(int thread_count)
{
    return thread_count == 1 || std::getenv("OCR_RS_MNN_NO_GLOBAL_LOCK") != nullptr;
}

// Number of CPUs this process may actually run on. `std::thread::hardware_concurrency`
// and sysconf(_SC_NPROCESSORS_ONLN) report every online CPU even under taskset/cgroup
// affinity, which is exactly where the low-core oversubscription came from.
static int available_cpu_count()
{
#if defined(__linux__)
    cpu_set_t set;
    CPU_ZERO(&set);
    if (sched_getaffinity(0, sizeof(set), &set) == 0)
    {
        int count = CPU_COUNT(&set);
        if (count > 0)
        {
            return count;
        }
    }
#endif
    unsigned int count = std::thread::hardware_concurrency();
    return count > 0 ? static_cast<int>(count) : 1;
}


// ============== Internal Structures ==============

struct MNN_SharedRuntime
{
    MNN::BackendConfig backend_config;
    MNN::ScheduleConfig schedule_config;
    int thread_count;
    int precision_mode;
};

struct MNN_InferenceEngine
{
    std::unique_ptr<MNN::Interpreter> interpreter;
    MNN::Session *default_session;
    std::mutex mutex;
    std::mutex io_mutex;
    std::string last_error;

    std::vector<int> input_shape;
    std::vector<int> output_shape;
    MNN::Tensor *input_tensor;
    MNN::Tensor *output_tensor;

    // Last shape a dynamic session was planned for. Reusing it avoids one
    // resizeTensor + resizeSession per recognition batch/row.
    bool has_dynamic_shape;
    std::vector<int> dynamic_shape;
    std::vector<float> input_scratch;
    std::vector<float> output_scratch;
    bool dynamic_direct_input;

    unsigned long long stat_resize_calls;
    unsigned long long stat_resize_skips;
    unsigned long long stat_direct_inputs;
    unsigned long long stat_direct_outputs;
    unsigned long long stat_input_copy_bytes;
    unsigned long long stat_output_copy_bytes;

    MNN_SharedRuntime *runtime; // Optional shared runtime
    bool owns_runtime;
    // Worker threads this engine was created with; 1 means it may skip the
    // process-global inference lock (see skip_global_inference_lock).
    int thread_count;

    MNN_InferenceEngine() : default_session(nullptr), input_tensor(nullptr),
                            output_tensor(nullptr), has_dynamic_shape(false),
                            dynamic_direct_input(false), stat_resize_calls(0),
                            stat_resize_skips(0), stat_direct_inputs(0),
                            stat_direct_outputs(0), stat_input_copy_bytes(0),
                            stat_output_copy_bytes(0), runtime(nullptr),
                            owns_runtime(false), thread_count(0) {}
};

struct MNN_SingleSession
{
    MNN::Session *session;
    MNN_InferenceEngine *engine;
    std::string last_error;
    MNN::Tensor *input_tensor;
    MNN::Tensor *output_tensor;

    MNN_SingleSession() : session(nullptr), engine(nullptr),
                          input_tensor(nullptr), output_tensor(nullptr) {}
};

struct MNN_SessionPool
{
    MNN_InferenceEngine *engine;
    std::vector<MNN::Session *> sessions;
    std::vector<MNN::Tensor *> input_tensors;
    std::vector<MNN::Tensor *> output_tensors;

    std::mutex mutex;
    std::condition_variable cv;
    std::queue<size_t> available_sessions;
    std::string last_error;
};

// ============== Helper Functions ==============

// Initialize schedule and backend configs from MNNR_Config.
// Caller must ensure `schedule` and `backend` outlive any use of schedule.backendConfig.
static void init_schedule_config(MNN::ScheduleConfig &schedule, MNN::BackendConfig &backend, const MNNR_Config *config)
{
    schedule.type = (config) ? static_cast<MNNForwardType>(config->forward_type) : MNN_FORWARD_CPU;
    schedule.numThread = config ? config->thread_count : 4;
    if (schedule.numThread <= 0)
    {
        schedule.numThread = 4;
    }

    if (config)
    {
        switch (config->precision_mode)
        {
        case 1:
            backend.precision = MNN::BackendConfig::Precision_Low;
            break;
        case 2:
            backend.precision = MNN::BackendConfig::Precision_High;
            break;
        default:
            backend.precision = MNN::BackendConfig::Precision_Normal;
            break;
        }
    }
    schedule.backendConfig = &backend;
}

static bool init_engine_tensors(MNN_InferenceEngine *engine)
{
    if (!engine->interpreter || !engine->default_session)
    {
        return false;
    }

    // Get input tensor
    auto input_map = engine->interpreter->getSessionInputAll(engine->default_session);
    if (input_map.empty())
    {
        engine->last_error = "No input tensors found";
        return false;
    }

    engine->input_tensor = input_map.begin()->second;
    auto input_shape_vec = engine->input_tensor->shape();
    engine->input_shape.assign(input_shape_vec.begin(), input_shape_vec.end());

    // Get output tensor
    auto output_map = engine->interpreter->getSessionOutputAll(engine->default_session);
    if (output_map.empty())
    {
        engine->last_error = "No output tensors found";
        return false;
    }

    engine->output_tensor = output_map.begin()->second;
    auto output_shape_vec = engine->output_tensor->shape();
    engine->output_shape.assign(output_shape_vec.begin(), output_shape_vec.end());

    return true;
}

// ============== Version & Info ==============

const char *mnnr_get_version(void)
{
    return MNN_VERSION;
}

bool mnnr_is_backend_available(int32_t forward_type)
{
    if (forward_type < MNN_FORWARD_CPU || forward_type >= MNN_FORWARD_ALL)
    {
        return false;
    }
    return MNN::MNNGetExtraRuntimeCreator(static_cast<MNNForwardType>(forward_type)) != nullptr;
}

// ============== Shared Runtime API ==============

MNN_SharedRuntime *mnnr_create_runtime(const MNNR_Config *config)
{
    auto runtime = new MNN_SharedRuntime();

    runtime->thread_count = config ? config->thread_count : 4;
    if (runtime->thread_count <= 0)
    {
        // `0` means "fit this machine". Cap at 4 to keep the historical
        // large-core plan (and its output/cache shape) while removing the
        // 4-thread oversubscription on 1-2 core hosts.
        int cores = available_cpu_count();
        runtime->thread_count = cores < 4 ? cores : 4;
        if (runtime->thread_count < 1)
        {
            runtime->thread_count = 1;
        }
    }

    runtime->precision_mode = config ? config->precision_mode : 0;

    runtime->schedule_config.type = (config) ? static_cast<MNNForwardType>(config->forward_type) : MNN_FORWARD_CPU;
    runtime->schedule_config.numThread = runtime->thread_count;

    switch (runtime->precision_mode)
    {
    case 1:
        runtime->backend_config.precision = MNN::BackendConfig::Precision_Low;
        break;
    case 2:
        runtime->backend_config.precision = MNN::BackendConfig::Precision_High;
        break;
    default:
        runtime->backend_config.precision = MNN::BackendConfig::Precision_Normal;
        break;
    }
    runtime->schedule_config.backendConfig = &runtime->backend_config;

    return runtime;
}

void mnnr_destroy_runtime(MNN_SharedRuntime *runtime)
{
    delete runtime;
}

// ============== Inference Engine API ==============

MNN_InferenceEngine *mnnr_create_engine(
    const void *buffer,
    size_t size,
    const MNNR_Config *config)
{
    if (!buffer || size == 0)
    {
        return nullptr;
    }

    auto engine = new MNN_InferenceEngine();
    engine->thread_count = config ? config->thread_count : 0;

    // Create interpreter from buffer
    engine->interpreter.reset(MNN::Interpreter::createFromBuffer(buffer, size));
    if (!engine->interpreter)
    {
        engine->last_error = "Failed to create interpreter from buffer";
        delete engine;
        return nullptr;
    }

    // Create default session
    MNN::ScheduleConfig schedule;
    MNN::BackendConfig backend;
    init_schedule_config(schedule, backend, config);
    engine->default_session = engine->interpreter->createSession(schedule);
    if (!engine->default_session)
    {
        engine->last_error = "Failed to create default session";
        delete engine;
        return nullptr;
    }

    // Initialize tensors
    if (!init_engine_tensors(engine))
    {
        delete engine;
        return nullptr;
    }

    return engine;
}

MNN_InferenceEngine *mnnr_create_engine_with_runtime(
    const void *buffer,
    size_t size,
    MNN_SharedRuntime *runtime)
{
    if (!buffer || size == 0 || !runtime)
    {
        return nullptr;
    }

    auto engine = new MNN_InferenceEngine();
    engine->runtime = runtime;
    engine->owns_runtime = false;
    engine->thread_count = runtime->thread_count;

    // Create interpreter from buffer
    engine->interpreter.reset(MNN::Interpreter::createFromBuffer(buffer, size));
    if (!engine->interpreter)
    {
        engine->last_error = "Failed to create interpreter from buffer";
        delete engine;
        return nullptr;
    }

    // Create session using shared runtime config
    engine->default_session = engine->interpreter->createSession(runtime->schedule_config);
    if (!engine->default_session)
    {
        engine->last_error = "Failed to create session with shared runtime";
        delete engine;
        return nullptr;
    }

    // Initialize tensors
    if (!init_engine_tensors(engine))
    {
        delete engine;
        return nullptr;
    }

    return engine;
}

void mnnr_destroy_engine(MNN_InferenceEngine *engine)
{
    if (engine)
    {
        if (engine->default_session && engine->interpreter)
        {
            engine->interpreter->releaseSession(engine->default_session);
        }
        delete engine;
    }
}

MNNR_ErrorCode mnnr_get_input_shape(
    const MNN_InferenceEngine *engine,
    size_t *dims,
    size_t *out_ndims)
{
    if (!engine || !dims || !out_ndims)
    {
        return MNNR_ERROR_INVALID_PARAMETER;
    }

    *out_ndims = engine->input_shape.size();
    for (size_t i = 0; i < engine->input_shape.size() && i < 8; i++)
    {
        dims[i] = static_cast<size_t>(engine->input_shape[i]);
    }

    return MNNR_SUCCESS;
}

MNNR_ErrorCode mnnr_get_output_shape(
    const MNN_InferenceEngine *engine,
    size_t *dims,
    size_t *out_ndims)
{
    if (!engine || !dims || !out_ndims)
    {
        return MNNR_ERROR_INVALID_PARAMETER;
    }

    *out_ndims = engine->output_shape.size();
    for (size_t i = 0; i < engine->output_shape.size() && i < 8; i++)
    {
        dims[i] = static_cast<size_t>(engine->output_shape[i]);
    }

    return MNNR_SUCCESS;
}

MNNR_ErrorCode mnnr_run_inference(
    MNN_InferenceEngine *engine,
    const float *input_data,
    size_t input_size,
    float *output_data,
    size_t output_size)
{
    if (!engine || !input_data || !output_data)
    {
        return MNNR_ERROR_INVALID_PARAMETER;
    }

    // Use global lock to serialize MNN inference (thread pool limit)
    // Experiment knob: the production wrapper serializes every MNN run with a
    // process-global mutex. Row-level parallelism needs it off to be measured.
    std::unique_lock<std::mutex> global_lock(
        g_mnn_inference_mutex, std::defer_lock);
    if (!skip_global_inference_lock(engine->thread_count)) {
        global_lock.lock();
    }
    std::lock_guard<std::mutex> lock(engine->mutex);

    // Calculate expected sizes
    size_t expected_input = 1;
    for (int dim : engine->input_shape)
    {
        expected_input *= dim;
    }

    size_t expected_output = 1;
    for (int dim : engine->output_shape)
    {
        expected_output *= dim;
    }

    if (input_size != expected_input || output_size != expected_output)
    {
        engine->last_error = "Input/output size mismatch";
        return MNNR_ERROR_INVALID_PARAMETER;
    }

    // Create host tensor and copy input data
    auto input_host = make_unique_ptr<MNN::Tensor>(engine->input_tensor, MNN::Tensor::CAFFE);
    std::memcpy(input_host->host<float>(), input_data, input_size * sizeof(float));
    engine->input_tensor->copyFromHostTensor(input_host.get());

    // Run inference
    MNN::ErrorCode code = engine->interpreter->runSession(engine->default_session);
    if (code != MNN::NO_ERROR)
    {
        engine->last_error = "Inference failed";
        return MNNR_ERROR_RUNTIME_ERROR;
    }

    // Copy output data
    auto output_host = make_unique_ptr<MNN::Tensor>(engine->output_tensor, MNN::Tensor::CAFFE);
    engine->output_tensor->copyToHostTensor(output_host.get());
    std::memcpy(output_data, output_host->host<float>(), output_size * sizeof(float));

    return MNNR_SUCCESS;
}

const char *mnnr_get_last_error(const MNN_InferenceEngine *engine)
{
    if (!engine)
    {
        return "Engine is null";
    }
    return engine->last_error.c_str();
}

// ============== Session Pool API ==============

MNN_SessionPool *mnnr_create_session_pool(
    MNN_InferenceEngine *engine,
    size_t pool_size,
    const MNNR_Config *config)
{
    if (!engine || pool_size == 0)
    {
        return nullptr;
    }

    auto pool = new MNN_SessionPool();
    pool->engine = engine;

    MNN::ScheduleConfig schedule;
    MNN::BackendConfig backend;
    init_schedule_config(schedule, backend, config);

    // Create sessions
    for (size_t i = 0; i < pool_size; i++)
    {
        MNN::Session *session = engine->interpreter->createSession(schedule);
        if (!session)
        {
            // Cleanup on failure
            for (auto s : pool->sessions)
            {
                engine->interpreter->releaseSession(s);
            }
            // Note: input/output tensors are owned by MNN sessions, not by us.
            // They will be freed when sessions are released above.
            delete pool;
            return nullptr;
        }

        pool->sessions.push_back(session);
        pool->available_sessions.push(i);

        // Get input/output tensors for this session
        auto input_map = engine->interpreter->getSessionInputAll(session);
        auto output_map = engine->interpreter->getSessionOutputAll(session);

        pool->input_tensors.push_back(input_map.begin()->second);
        pool->output_tensors.push_back(output_map.begin()->second);
    }

    return pool;
}

void mnnr_destroy_session_pool(MNN_SessionPool *pool)
{
    if (pool)
    {
        for (auto session : pool->sessions)
        {
            if (pool->engine && pool->engine->interpreter)
            {
                pool->engine->interpreter->releaseSession(session);
            }
        }
        delete pool;
    }
}

MNNR_ErrorCode mnnr_session_pool_run(
    MNN_SessionPool *pool,
    const float *input_data,
    size_t input_size,
    float *output_data,
    size_t output_size)
{
    if (!pool || !input_data || !output_data)
    {
        return MNNR_ERROR_INVALID_PARAMETER;
    }

    // Acquire a session (this will block if all sessions are busy)
    size_t session_idx;
    {
        std::unique_lock<std::mutex> lock(pool->mutex);
        pool->cv.wait(lock, [pool]
                      { return !pool->available_sessions.empty(); });
        session_idx = pool->available_sessions.front();
        pool->available_sessions.pop();
    }

    // Run inference with global lock to serialize MNN thread pool access
    MNNR_ErrorCode result = MNNR_SUCCESS;

    auto *session = pool->sessions[session_idx];
    auto *input_tensor = pool->input_tensors[session_idx];
    auto *output_tensor = pool->output_tensors[session_idx];

    // Create host tensor and copy input (can be done outside the global lock)
    auto input_host = make_unique_ptr<MNN::Tensor>(input_tensor, MNN::Tensor::CAFFE);
    std::memcpy(input_host->host<float>(), input_data, input_size * sizeof(float));

    {
        // Global lock for MNN inference to avoid thread pool exhaustion
        // Experiment knob: the production wrapper serializes every MNN run with a
    // process-global mutex. Row-level parallelism needs it off to be measured.
    std::unique_lock<std::mutex> global_lock(
        g_mnn_inference_mutex, std::defer_lock);
    if (!skip_global_inference_lock(pool->engine->thread_count)) {
        global_lock.lock();
    }

        input_tensor->copyFromHostTensor(input_host.get());

        // Run inference
        MNN::ErrorCode code = pool->engine->interpreter->runSession(session);
        if (code != MNN::NO_ERROR)
        {
            pool->last_error = "Session pool inference failed";
            result = MNNR_ERROR_RUNTIME_ERROR;
        }
        else
        {
            // Copy output
            auto output_host = make_unique_ptr<MNN::Tensor>(output_tensor, MNN::Tensor::CAFFE);
            output_tensor->copyToHostTensor(output_host.get());
            std::memcpy(output_data, output_host->host<float>(), output_size * sizeof(float));
        }
    }

    // Release session
    {
        std::lock_guard<std::mutex> lock(pool->mutex);
        pool->available_sessions.push(session_idx);
    }
    pool->cv.notify_one();

    return result;
}

size_t mnnr_session_pool_available(const MNN_SessionPool *pool)
{
    if (!pool)
    {
        return 0;
    }
    std::lock_guard<std::mutex> lock(const_cast<MNN_SessionPool *>(pool)->mutex);
    return pool->available_sessions.size();
}

const char *mnnr_session_pool_get_last_error(const MNN_SessionPool *pool)
{
    if (!pool)
    {
        return "Pool is null";
    }
    return pool->last_error.c_str();
}

// ============== Single Session API ==============

MNN_SingleSession *mnnr_create_session(
    MNN_InferenceEngine *engine,
    const MNNR_Config *config)
{
    if (!engine)
    {
        return nullptr;
    }

    auto session = new MNN_SingleSession();
    session->engine = engine;

    MNN::ScheduleConfig schedule;
    MNN::BackendConfig backend;
    init_schedule_config(schedule, backend, config);
    session->session = engine->interpreter->createSession(schedule);

    if (!session->session)
    {
        delete session;
        return nullptr;
    }

    // Get tensors
    auto input_map = engine->interpreter->getSessionInputAll(session->session);
    auto output_map = engine->interpreter->getSessionOutputAll(session->session);

    if (input_map.empty() || output_map.empty())
    {
        engine->interpreter->releaseSession(session->session);
        delete session;
        return nullptr;
    }

    session->input_tensor = input_map.begin()->second;
    session->output_tensor = output_map.begin()->second;

    return session;
}

void mnnr_destroy_session(MNN_SingleSession *session)
{
    if (session)
    {
        if (session->session && session->engine && session->engine->interpreter)
        {
            session->engine->interpreter->releaseSession(session->session);
        }
        delete session;
    }
}

MNNR_ErrorCode mnnr_run_inference_with_session(
    MNN_SingleSession *session,
    const float *input_data,
    size_t input_size,
    float *output_data,
    size_t output_size)
{
    if (!session || !input_data || !output_data)
    {
        return MNNR_ERROR_INVALID_PARAMETER;
    }

    // Create host tensor and copy input (outside lock)
    auto input_host = make_unique_ptr<MNN::Tensor>(session->input_tensor, MNN::Tensor::CAFFE);
    std::memcpy(input_host->host<float>(), input_data, input_size * sizeof(float));

    {
        // Global lock for MNN inference to avoid thread pool exhaustion
        // Experiment knob: the production wrapper serializes every MNN run with a
    // process-global mutex. Row-level parallelism needs it off to be measured.
    std::unique_lock<std::mutex> global_lock(
        g_mnn_inference_mutex, std::defer_lock);
    if (!skip_global_inference_lock(session->engine->thread_count)) {
        global_lock.lock();
    }

        session->input_tensor->copyFromHostTensor(input_host.get());

        // Run inference
        MNN::ErrorCode code = session->engine->interpreter->runSession(session->session);
        if (code != MNN::NO_ERROR)
        {
            session->last_error = "Session inference failed";
            return MNNR_ERROR_RUNTIME_ERROR;
        }

        // Copy output
        auto output_host = make_unique_ptr<MNN::Tensor>(session->output_tensor, MNN::Tensor::CAFFE);
        session->output_tensor->copyToHostTensor(output_host.get());
        std::memcpy(output_data, output_host->host<float>(), output_size * sizeof(float));
    }

    return MNNR_SUCCESS;
}

const char *mnnr_session_get_last_error(const MNN_SingleSession *session)
{
    if (!session)
    {
        return "Session is null";
    }
    return session->last_error.c_str();
}

// ============== Dynamic Shape API ==============

// Re-plan the default session only when the requested shape differs from the
// last one. Dynamic recognition alternates between a handful of bucket shapes,
// so this removes most resizeSession calls without caching whole sessions.
static bool ensure_dynamic_shape(MNN_InferenceEngine *engine,
                                 const std::vector<int> &shape,
                                 size_t total_input_size)
{
    const char *cache_env = std::getenv("OCR_RS_MNN_RESIZE_CACHE");
    bool cache_enabled = cache_env == nullptr || std::strcmp(cache_env, "0") != 0;
    if (cache_enabled && engine->has_dynamic_shape && engine->dynamic_shape == shape)
    {
        engine->stat_resize_skips++;
        return true;
    }

    engine->interpreter->resizeTensor(engine->input_tensor, shape);
    engine->interpreter->resizeSession(engine->default_session);
    engine->stat_resize_calls++;

    auto input_map = engine->interpreter->getSessionInputAll(engine->default_session);
    auto output_map = engine->interpreter->getSessionOutputAll(engine->default_session);
    if (input_map.empty() || output_map.empty())
    {
        engine->last_error = "No input/output tensors found after resize";
        return false;
    }
    engine->input_tensor = input_map.begin()->second;
    engine->output_tensor = output_map.begin()->second;
    engine->dynamic_shape = shape;
    engine->has_dynamic_shape = true;
    engine->input_scratch.resize(total_input_size);
    return true;
}

static bool host_caffe(const MNN::Tensor *tensor)
{
    return tensor != nullptr && tensor->getDimensionType() == MNN::Tensor::CAFFE &&
           tensor->host<float>() != nullptr;
}

MNNR_ErrorCode mnnr_run_dynamic_begin(
    MNN_InferenceEngine *engine,
    const size_t *input_dims,
    size_t input_ndims,
    float **input_data,
    size_t *input_size)
{
    if (!engine || !input_dims || !input_data || !input_size)
    {
        return MNNR_ERROR_INVALID_PARAMETER;
    }

    engine->io_mutex.lock();
    std::vector<int> shape(input_ndims);
    size_t total_input_size = 1;
    for (size_t i = 0; i < input_ndims; i++)
    {
        shape[i] = static_cast<int>(input_dims[i]);
        total_input_size *= input_dims[i];
    }
    if (!ensure_dynamic_shape(engine, shape, total_input_size))
    {
        engine->io_mutex.unlock();
        return MNNR_ERROR_RUNTIME_ERROR;
    }

    engine->dynamic_direct_input = host_caffe(engine->input_tensor);
    if (engine->dynamic_direct_input)
    {
        *input_data = engine->input_tensor->host<float>();
        engine->stat_direct_inputs++;
    }
    else
    {
        *input_data = engine->input_scratch.data();
        engine->stat_input_copy_bytes += total_input_size * sizeof(float);
    }
    *input_size = total_input_size;
    return MNNR_SUCCESS;
}

MNNR_ErrorCode mnnr_run_dynamic_end(
    MNN_InferenceEngine *engine,
    const float **output_data,
    size_t *output_size,
    size_t *output_dims,
    size_t *output_ndims)
{
    if (!engine || !output_data || !output_size || !output_dims || !output_ndims)
    {
        engine->io_mutex.unlock();
        return MNNR_ERROR_INVALID_PARAMETER;
    }

    if (!engine->dynamic_direct_input)
    {
        auto input_host =
            make_unique_ptr<MNN::Tensor>(engine->input_tensor, MNN::Tensor::CAFFE);
        std::memcpy(input_host->host<float>(), engine->input_scratch.data(),
                    engine->input_scratch.size() * sizeof(float));
        engine->input_tensor->copyFromHostTensor(input_host.get());
    }

    std::unique_lock<std::mutex> global_lock(g_mnn_inference_mutex, std::defer_lock);
    if (!skip_global_inference_lock(engine->thread_count))
    {
        global_lock.lock();
    }
    auto run_started = std::chrono::steady_clock::now();
    MNN::ErrorCode code = engine->interpreter->runSession(engine->default_session);
    double run_ms = std::chrono::duration<double, std::milli>(
                        std::chrono::steady_clock::now() - run_started)
                        .count();
    if (code != MNN::NO_ERROR)
    {
        engine->last_error = "Dynamic inference failed";
        engine->io_mutex.unlock();
        return MNNR_ERROR_RUNTIME_ERROR;
    }

    auto output_map = engine->interpreter->getSessionOutputAll(engine->default_session);
    if (output_map.empty())
    {
        engine->last_error = "No output tensors found";
        engine->io_mutex.unlock();
        return MNNR_ERROR_RUNTIME_ERROR;
    }
    engine->output_tensor = output_map.begin()->second;

    auto output_shape = engine->output_tensor->shape();
    *output_ndims = output_shape.size();
    size_t total_output_size = 1;
    for (size_t i = 0; i < output_shape.size() && i < 8; i++)
    {
        output_dims[i] = static_cast<size_t>(output_shape[i]);
        total_output_size *= output_shape[i];
    }
    *output_size = total_output_size;

    if (host_caffe(engine->output_tensor))
    {
        *output_data = engine->output_tensor->host<float>();
        engine->stat_direct_outputs++;
    }
    else
    {
        engine->output_scratch.resize(total_output_size);
        auto output_host =
            make_unique_ptr<MNN::Tensor>(engine->output_tensor, MNN::Tensor::CAFFE);
        engine->output_tensor->copyToHostTensor(output_host.get());
        std::memcpy(engine->output_scratch.data(), output_host->host<float>(),
                    total_output_size * sizeof(float));
        *output_data = engine->output_scratch.data();
        engine->stat_output_copy_bytes += total_output_size * sizeof(float);
    }

    if (std::getenv("OCR_RS_MNN_IO_PROBE") != nullptr)
    {
        static std::atomic<long> probe_count(0);
        long n = probe_count.fetch_add(1);
        if (n < 2000)
        {
            std::fprintf(stderr,
                         "PROBE io run=%.3fms direct_in=%d direct_out=%d shape=%zu "
                         "resize=%llu skip=%llu\n",
                         run_ms, engine->dynamic_direct_input ? 1 : 0,
                         host_caffe(engine->output_tensor) ? 1 : 0, total_output_size,
                         engine->stat_resize_calls, engine->stat_resize_skips);
        }
    }

    engine->io_mutex.unlock();
    return MNNR_SUCCESS;
}

void mnnr_get_io_stats(
    MNN_InferenceEngine *engine,
    unsigned long long *resize_calls,
    unsigned long long *resize_skips,
    unsigned long long *direct_inputs,
    unsigned long long *direct_outputs,
    unsigned long long *input_copy_bytes,
    unsigned long long *output_copy_bytes)
{
    if (!engine)
    {
        return;
    }
    if (resize_calls)
        *resize_calls = engine->stat_resize_calls;
    if (resize_skips)
        *resize_skips = engine->stat_resize_skips;
    if (direct_inputs)
        *direct_inputs = engine->stat_direct_inputs;
    if (direct_outputs)
        *direct_outputs = engine->stat_direct_outputs;
    if (input_copy_bytes)
        *input_copy_bytes = engine->stat_input_copy_bytes;
    if (output_copy_bytes)
        *output_copy_bytes = engine->stat_output_copy_bytes;
}

MNNR_ErrorCode mnnr_run_inference_dynamic(
    MNN_InferenceEngine *engine,
    const float *input_data,
    const size_t *input_dims,
    size_t input_ndims,
    float **output_data,
    size_t *output_size,
    size_t *output_dims,
    size_t *output_ndims)
{
    if (!engine || !input_data || !input_dims || !output_data || !output_size || !output_dims || !output_ndims)
    {
        return MNNR_ERROR_INVALID_PARAMETER;
    }

    // Experiment knob: the production wrapper serializes every MNN run with a
    // process-global mutex. Row-level parallelism needs it off to be measured.
    std::unique_lock<std::mutex> global_lock(
        g_mnn_inference_mutex, std::defer_lock);
    if (!skip_global_inference_lock(engine->thread_count)) {
        global_lock.lock();
    }
    std::lock_guard<std::mutex> lock(engine->mutex);

    // Build new input shape
    std::vector<int> new_shape(input_ndims);
    size_t total_input_size = 1;
    for (size_t i = 0; i < input_ndims; i++)
    {
        new_shape[i] = static_cast<int>(input_dims[i]);
        total_input_size *= input_dims[i];
    }

    // Resize input tensor
    auto resize_started = std::chrono::steady_clock::now();
    engine->interpreter->resizeTensor(engine->input_tensor, new_shape);
    engine->interpreter->resizeSession(engine->default_session);
    double resize_ms = std::chrono::duration<double, std::milli>(
                           std::chrono::steady_clock::now() - resize_started)
                           .count();

    // Get the updated input tensor after resize
    auto input_map = engine->interpreter->getSessionInputAll(engine->default_session);
    if (input_map.empty())
    {
        engine->last_error = "No input tensors found after resize";
        return MNNR_ERROR_RUNTIME_ERROR;
    }
    engine->input_tensor = input_map.begin()->second;

    // Create host tensor and copy input data
    auto copy_in_started = std::chrono::steady_clock::now();
    auto input_host = make_unique_ptr<MNN::Tensor>(engine->input_tensor, MNN::Tensor::CAFFE);
    std::memcpy(input_host->host<float>(), input_data, total_input_size * sizeof(float));
    engine->input_tensor->copyFromHostTensor(input_host.get());
    double copy_in_ms = std::chrono::duration<double, std::milli>(
                            std::chrono::steady_clock::now() - copy_in_started)
                            .count();

    // Run inference
    auto run_started = std::chrono::steady_clock::now();
    MNN::ErrorCode code = engine->interpreter->runSession(engine->default_session);
    double run_ms = std::chrono::duration<double, std::milli>(
                        std::chrono::steady_clock::now() - run_started)
                        .count();
    if (code != MNN::NO_ERROR)
    {
        engine->last_error = "Dynamic inference failed";
        return MNNR_ERROR_RUNTIME_ERROR;
    }

    // Get output tensor after inference
    auto output_map = engine->interpreter->getSessionOutputAll(engine->default_session);
    if (output_map.empty())
    {
        engine->last_error = "No output tensors found";
        return MNNR_ERROR_RUNTIME_ERROR;
    }
    engine->output_tensor = output_map.begin()->second;

    // Get output shape
    auto output_shape = engine->output_tensor->shape();
    *output_ndims = output_shape.size();
    size_t total_output_size = 1;
    for (size_t i = 0; i < output_shape.size() && i < 8; i++)
    {
        output_dims[i] = static_cast<size_t>(output_shape[i]);
        total_output_size *= output_shape[i];
    }
    *output_size = total_output_size;

    // Allocate output buffer
    *output_data = new float[total_output_size];

    // Copy output data
    auto copy_out_started = std::chrono::steady_clock::now();
    auto output_host = make_unique_ptr<MNN::Tensor>(engine->output_tensor, MNN::Tensor::CAFFE);
    engine->output_tensor->copyToHostTensor(output_host.get());
    std::memcpy(*output_data, output_host->host<float>(), total_output_size * sizeof(float));
    double copy_out_ms = std::chrono::duration<double, std::milli>(
                             std::chrono::steady_clock::now() - copy_out_started)
                             .count();

    if (std::getenv("OCR_RS_MNN_IO_PROBE") != nullptr)
    {
        static std::atomic<long> probe_count(0);
        long n = probe_count.fetch_add(1);
        if (n < 400)
        {
            const char *in_type = engine->input_tensor->getDimensionType() == MNN::Tensor::CAFFE
                                      ? "CAFFE"
                                      : (engine->input_tensor->getDimensionType() == MNN::Tensor::CAFFE_C4
                                             ? "CAFFE_C4"
                                             : "TENSORFLOW");
            const char *out_type = engine->output_tensor->getDimensionType() == MNN::Tensor::CAFFE
                                       ? "CAFFE"
                                       : (engine->output_tensor->getDimensionType() == MNN::Tensor::CAFFE_C4
                                              ? "CAFFE_C4"
                                              : "TENSORFLOW");
            std::fprintf(stderr,
                         "PROBE io resize=%.3fms copy_in=%.3fms run=%.3fms copy_out=%.3fms "
                         "in=%s in_host=%d out=%s out_host=%d shape=%zu\n",
                         resize_ms, copy_in_ms, run_ms, copy_out_ms, in_type,
                         engine->input_tensor->host<float>() != nullptr ? 1 : 0, out_type,
                         engine->output_tensor->host<float>() != nullptr ? 1 : 0,
                         total_output_size);
        }
    }

    return MNNR_SUCCESS;
}

void mnnr_free_output(float *output_data)
{
    delete[] output_data;
}
