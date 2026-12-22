/////////////////////////////////////////////////////////////
//
// Saturn project: Artix7 FPGA + Raspberry Pi4 Compute Module
// PCI Express interface from linux on Raspberry pi
// this application uses C code to emulate HPSDR protocol 2 
//
// copyright Laurence Barker November 2021
// licenced under GNU GPL3
//
// InSpkrAudio.c:
//
// handle "incoming speaker audio" message
//
//////////////////////////////////////////////////////////////

#include "threaddata.h"
#include <stdint.h>
#include "../common/saturntypes.h"
#include "InSpkrAudio.h"
#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <stddef.h>
#include <unistd.h>
#include <stdio.h>
#include <string.h>
#include <pthread.h>
#include <sched.h>
#include <poll.h>
#include <sys/socket.h>
#include <time.h>
#include <syscall.h>
#include "controller_lease.h"
#include "protocol2_control.h"
#include "../common/saturnregisters.h"
#include "../common/saturndrivers.h"
#include "../common/hwaccess.h"
#include "../common/byteio.h"
#include "../common/p23_perf_telemetry.h"


#define VSPKSAMPLESPERFRAME 64                      // samples per UDP frame
#define VMEMWORDSPERFRAME 32                        // 8 byte writes per UDP msg
#define VSPKSAMPLESPERMEMWORD 2                     // 2 samples (each 4 bytres) per 8 byte word
#define VDMABUFFERSIZE 32768						// memory buffer to reserve
#define VALIGNMENT 4096                             // buffer alignment
#define VBASE 0x1000								// DMA start at 4K into buffer
#define VDMATRANSFERSIZE 256                        // write 1 message at a time
#define VSPKNORMALQUEUEFRAMES 3                     // normal queue depth before a DMA write
#define VSPKPREFILLQUEUEFRAMES 6                    // minimum frames to prefer when rebuilding speaker reserve
#define VSPKMAXRECVBATCHFRAMES 8                    // max speaker packets we read per socket wakeup
#define VSPKSOFTQUEUEFRAMES 32                      // software reserve to absorb jitter across wakeups
#define VSPKMAXDMAWRITEFRAMES 12                    // max speaker frames we coalesce into one DMA write
#define VSTARTUPDELAY 100                           // 100 messages (~100ms) before reporting under or overflows
#define VSTARTUPGRACEFRAMES 200                     // shorter receive waits during the first ~267 ms of each activation
#define VSPKPREFILLLOWFRAMES 6                      // re-enter prefill when speaker FIFO reserve drops below this
#define VSPKPREFILLHIGHFRAMES 16                    // refill toward this reserve before leaving prefill mode
#define VSPKMAXQUEUEAGEUS 3000U                     // bound speaker latency while still allowing reserve building
#define VSPKMAXRECVWAITUS 500U                      // re-check FIFO state frequently once speaker data is queued
#define VSPKIDLEPOLLUS 1000U                        // wake periodically while active so speaker gaps do not hide behind a blocking recv
#define VSPKSTALLDETECTUS 20000U                    // only treat a prolonged empty receive queue as a true speaker stream stall
#define VSPKEMERGENCYLOWFRAMES 4                    // treat speaker FIFO below this as an emergency refill case
#define VSPKEMERGENCYQUEUEFRAMES 2                  // minimum frames to flush once speaker FIFO is near empty
#define VSPKEMERGENCYMAXQUEUEAGEUS 750U             // do not let queued speaker audio age longer in emergency mode
#define VSPKGAPSILENCELOWFRAMES 4                   // once a stream gap is active, keep at least this many silence frames queued in hardware
#define VSPKGAPSILENCEHIGHFRAMES 6                  // refill only a small silence cushion so resumed audio is not delayed too much
#define VSPKGAPSILENCEMAXWRITEFRAMES 4              // bound per-write silence injection during a stream gap
#define VSPKMAXSEQUENCEGAPSILENCE 8                 // bridge short speaker packet gaps in-order without flushing the reserve queue

typedef enum
{
    eSpeakerWriteModeUnknown = 0,
    eSpeakerWriteModeNormal = 1,
    eSpeakerWriteModePrefill = 2,
    eSpeakerWriteModeEmergency = 3,
    eSpeakerWriteModeGapFill = 4
} ESpeakerWriteMode;

static uint64_t GetMonotonicTimeNs(void);

static uint64_t NoteSpeakerUnderflow(bool ReportingEnabled, bool Underflowed, bool *UnderflowActive,
                                     unsigned int Current, uint32_t QueueFrames, uint64_t QueueAgeUs,
                                     bool PrefillIsActive, bool GapIsActive, uint64_t LoopGapNs,
                                     uint64_t ReceiveDurationNs, uint64_t DMAWriteDurationNs)
{
    uint8_t Mode = eSpeakerWriteModeUnknown;
    uint64_t EventMonotonicNs = 0;
    int EventThreadCPU = -1;

    if (!ReportingEnabled)
    {
        *UnderflowActive = false;
        return 0;
    }

    if (!Underflowed)
    {
        *UnderflowActive = false;
        return 0;
    }

    pthread_mutex_lock(&g_fifo_overflow_mutex);
    GlobalFIFOOverflows |= 0b00001000;
    pthread_mutex_unlock(&g_fifo_overflow_mutex);

    if (!*UnderflowActive)
    {
        P23PerfTelemetryCounterAdd(eP23PerfCounterFIFOSpkrUnder, 1U);
        if (QueueFrames == 0U)
            P23PerfTelemetryCounterAdd(eP23PerfCounterSpkrUnderQueueEmpty, 1U);
        else
            P23PerfTelemetryCounterAdd(eP23PerfCounterSpkrUnderQueueReady, 1U);

        if (GapIsActive)
            Mode = eSpeakerWriteModeGapFill;
        else if ((Current / VMEMWORDSPERFRAME) < VSPKEMERGENCYLOWFRAMES)
            Mode = eSpeakerWriteModeEmergency;
        else if (PrefillIsActive)
            Mode = eSpeakerWriteModePrefill;
        else
            Mode = eSpeakerWriteModeNormal;

        EventMonotonicNs = GetMonotonicTimeNs();
        EventThreadCPU = sched_getcpu();
        P23PerfTelemetrySetSpeakerThreadCPU(EventThreadCPU);
        P23PerfTelemetrySetSpeakerUnderrunContextWithPacing(
            QueueFrames,
            Current / VMEMWORDSPERFRAME,
            (QueueAgeUs > UINT32_MAX) ? UINT32_MAX : (uint32_t)QueueAgeUs,
            Mode,
            GapIsActive,
            LoopGapNs,
            ReceiveDurationNs,
            DMAWriteDurationNs,
            EventMonotonicNs,
            EventThreadCPU
        );
        *UnderflowActive = true;
    }

    if (UseDebug)
        printf("Codec speaker FIFO Underflowed, depth now = %d\n", Current);

    return EventMonotonicNs;
}

static uint64_t GetMonotonicTimeNs(void)
{
    struct timespec Now;

    if (clock_gettime(CLOCK_MONOTONIC, &Now) != 0)
        return 0;

    return ((uint64_t)Now.tv_sec * 1000000000ULL) + (uint64_t)Now.tv_nsec;
}

static uint64_t GetMonotonicElapsedNs(uint64_t StartNs)
{
    uint64_t FinishNs = GetMonotonicTimeNs();

    if((StartNs == 0U) || (FinishNs < StartNs))
        return 0;
    return FinishNs - StartNs;
}

static uint32_t GetSpeakerTargetFrames(unsigned int Current, bool *PrefillActive)
{
    const unsigned int LowWords = VSPKPREFILLLOWFRAMES * VMEMWORDSPERFRAME;
    const unsigned int HighWords = VSPKPREFILLHIGHFRAMES * VMEMWORDSPERFRAME;

    if (Current < LowWords)
        *PrefillActive = true;
    else if (Current >= HighWords)
        *PrefillActive = false;

    return *PrefillActive ? VSPKPREFILLQUEUEFRAMES : VSPKNORMALQUEUEFRAMES;
}

static uint32_t GetSpeakerWriteFrames(unsigned int Current, bool *PrefillActive,
                                      uint32_t QueuedFrames, uint64_t QueueAgeUs,
                                      bool *ImmediateRefill)
{
    unsigned int CurrentFrames = Current / VMEMWORDSPERFRAME;
    uint32_t TargetFrames = GetSpeakerTargetFrames(Current, PrefillActive);
    uint32_t FramesToWrite = 0;

    // Repeated one-frame writes to an empty FIFO can keep it at zero
    // reserve. Re-arm only after observing a cushion in hardware.
    if (CurrentFrames >= VSPKEMERGENCYLOWFRAMES)
        *ImmediateRefill = true;
    if (QueuedFrames == 0)
        return 0;

    if (CurrentFrames < VSPKEMERGENCYLOWFRAMES)
    {
        uint32_t RefillFrames = (CurrentFrames < VSPKPREFILLHIGHFRAMES)
            ? (VSPKPREFILLHIGHFRAMES - CurrentFrames)
            : VSPKEMERGENCYQUEUEFRAMES;

        if ((QueuedFrames >= VSPKEMERGENCYQUEUEFRAMES) || (QueueAgeUs >= VSPKEMERGENCYMAXQUEUEAGEUS))
            FramesToWrite = RefillFrames;
        else if ((Current == 0U) && *ImmediateRefill)
        {
            *ImmediateRefill = false;
            FramesToWrite = 1U;
        }
    }
    else if (*PrefillActive)
    {
        uint32_t RefillFrames = (CurrentFrames < VSPKPREFILLHIGHFRAMES)
            ? (VSPKPREFILLHIGHFRAMES - CurrentFrames)
            : TargetFrames;

        if ((QueuedFrames >= TargetFrames) || (QueueAgeUs >= VSPKMAXQUEUEAGEUS))
            FramesToWrite = RefillFrames;
    }
    else if ((QueuedFrames >= TargetFrames) || (QueueAgeUs >= VSPKMAXQUEUEAGEUS))
    {
        FramesToWrite = TargetFrames;
        if (QueuedFrames > (TargetFrames * 2U))
            FramesToWrite = QueuedFrames;
    }

    if (FramesToWrite > QueuedFrames)
        FramesToWrite = QueuedFrames;
    if (FramesToWrite > VSPKMAXDMAWRITEFRAMES)
        FramesToWrite = VSPKMAXDMAWRITEFRAMES;

    return FramesToWrite;
}

static uint32_t GetSpeakerGapSilenceFrames(unsigned int Current, uint32_t FreeFrames)
{
    unsigned int CurrentFrames = Current / VMEMWORDSPERFRAME;
    uint32_t FramesToWrite = 0;

    if (CurrentFrames >= VSPKGAPSILENCELOWFRAMES)
        return 0;

    if (CurrentFrames < VSPKGAPSILENCEHIGHFRAMES)
        FramesToWrite = VSPKGAPSILENCEHIGHFRAMES - CurrentFrames;

    if (FramesToWrite > FreeFrames)
        FramesToWrite = FreeFrames;
    if (FramesToWrite > VSPKGAPSILENCEMAXWRITEFRAMES)
        FramesToWrite = VSPKGAPSILENCEMAXWRITEFRAMES;

    return FramesToWrite;
}

// Monotonic deadline for this iteration. Never extend the oldest queued
// frame's original budget on a timeout, short batch, or interrupted wait.
static uint64_t SpeakerReceiveDeadlineNs(uint64_t NowNs, uint32_t QueueCount,
                                         uint64_t OldestNs, unsigned int FIFOFrames,
                                         uint32_t StartupGraceCount)
{
    if(QueueCount == 0U)
        return NowNs + VSPKIDLEPOLLUS * 1000ULL;
    bool Emergency = FIFOFrames < VSPKEMERGENCYLOWFRAMES;
    if((OldestNs == 0U) || (Emergency && QueueCount >= VSPKEMERGENCYQUEUEFRAMES))
        return NowNs;
    // When one frame is waiting for a batch, let a second packet wake us
    // instead of spinning on FIFO reads until the age limit expires.
    uint32_t AgeUs = Emergency ? VSPKEMERGENCYMAXQUEUEAGEUS : VSPKMAXQUEUEAGEUS;
    uint32_t PollUs = (Emergency || StartupGraceCount) ? VSPKMAXRECVWAITUS / 2U : VSPKMAXRECVWAITUS;
    uint64_t AgeLimitNs = OldestNs + AgeUs * 1000ULL;
    uint64_t PollLimitNs = NowNs + PollUs * 1000ULL;
    return AgeLimitNs < PollLimitNs ? AgeLimitNs : PollLimitNs;
}

static int ReceiveActiveSpeakerBatch(int FD, struct mmsghdr *Messages,
                                     unsigned int Count, uint64_t DeadlineNs)
{
    struct pollfd Socket = {.fd = FD, .events = POLLIN};
    uint64_t NowNs = GetMonotonicTimeNs();
    if((NowNs == 0U) || (NowNs >= DeadlineNs))
        return 0;
    uint64_t WaitNs = DeadlineNs - NowNs;
    struct timespec Timeout = {.tv_sec = 0, .tv_nsec = (long)WaitNs};

    // A socket receive timeout can span several scheduler ticks. Let ppoll
    // own the wait and never block again when consuming the ready batch.
    int Ready = ppoll(&Socket, 1, &Timeout, NULL);
    if(Ready <= 0)
        return Ready;
    if(Socket.revents & POLLNVAL)
    {
        errno = EBADF;
        return -1;
    }
    return recvmmsg(FD, Messages, Count, MSG_DONTWAIT, NULL);
}

static bool SpeakerOwnerCurrent(const struct sockaddr_in *Source, uint64_t StreamEpoch)
{
    uint64_t Epoch = 0;
    return atomic_load(&SDRActive) && !atomic_load(&ExitRequested) &&
           ControllerLeaseMatchesEpoch(Source, &Epoch) && (Epoch == StreamEpoch);
}

void *IncomingSpkrAudio(void *arg)                      // listener thread
{
    struct ThreadSocketData *ThreadData;                  // socket etc data for this thread
    uint8_t UDPInBuffers[VSPKMAXRECVBATCHFRAMES][VSPEAKERAUDIOSIZE];
    uint8_t QueueBuffers[VSPKSOFTQUEUEFRAMES][VDMATRANSFERSIZE];
    uint64_t QueueArrivalNs[VSPKSOFTQUEUEFRAMES];
    struct iovec IovecList[VSPKMAXRECVBATCHFRAMES];
    struct mmsghdr DatagramList[VSPKMAXRECVBATCHFRAMES];
    struct sockaddr_in SourceAddresses[VSPKMAXRECVBATCHFRAMES];
    unsigned int MsgIndex = 0;
    unsigned int FrameIndex = 0;
    int Received = 0;

//
// variables for DMA buffer 
//
    uint8_t* SpkWriteBuffer = NULL;							// data for DMA to write to spkr
    uint32_t SpkBufferSize = VDMABUFFERSIZE;
    unsigned char* SpkBasePtr;								// ptr to DMA location in spk memory
    uint32_t Depth = 0;
    int DMAWritefile_fd = -1;								// DMA read file device
    bool FIFOOverflow, FIFOUnderflow, FIFOOverThreshold;
    unsigned int Current = 0;                               // current occupied locations in FIFO
    unsigned int StartupCount = 0;                          // used to delay reporting of under & overflows
    uint32_t StartupGraceCount = 0;                         // short activation grace that prioritizes refill over waiting for more packets
    bool PrevSDRActive = false;                             // used to detect change of state
    bool ImmediateRefill = true;
    bool UnderflowActive = false;                           // tracks one continuous starvation episode
    bool PrefillActive = true;                              // maintains a speaker FIFO cushion after startup or underrun
    uint32_t QueueHead = 0;
    uint32_t QueueCount = 0;
    uint32_t FramesToWrite = 0;
    uint32_t SilenceFramesToWrite = 0;
    uint32_t WriteBytes = 0;
    unsigned int LastObservedFIFOFrames = VSPKPREFILLHIGHFRAMES;
    uint64_t QueueAgeUs = 0;
    uint64_t LastPacketNs = 0;
    uint64_t NowNs = 0;
    bool GapMuteActive = false;
    TP2SequenceTracker SequenceTracker = {0};
    uint64_t StreamEpoch = 0;
    struct sockaddr_in StreamSource = {0};
    struct sched_param SchedulingParameters = {0};
    uint64_t PreviousLoopStartNs = 0;
    uint64_t LoopStartNs = 0;
    uint64_t LoopGapNs = 0;
    uint64_t ReceiveStartNs = 0;
    uint64_t LastReceiveDurationNs = 0;
    uint64_t DMAWriteStartNs = 0;
    uint64_t LastDMAWriteDurationNs = 0;
    uint64_t UnderflowEventMonotonicNs = 0;
    uint64_t NewUnderflowEventMonotonicNs = 0;
    int SchedulingPolicy = -1;
    int ThreadCPU = -1;
    pid_t ThreadTid = 0;


    ThreadData = (struct ThreadSocketData *)arg;
    atomic_store(&ThreadData->Active, true);
    printf("spinning up speaker audio thread with port %u, pid=%ld\n", (unsigned int)atomic_load(&ThreadData->Portid), syscall(SYS_gettid));
    ApplyCriticalAudioThreadRuntime("Speaker audio");
    ThreadTid = (pid_t)syscall(SYS_gettid);
    if(pthread_getschedparam(pthread_self(), &SchedulingPolicy, &SchedulingParameters) != 0)
    {
        SchedulingPolicy = -1;
        SchedulingParameters.sched_priority = -1;
    }
    ThreadCPU = sched_getcpu();
    P23PerfTelemetrySetSpeakerThread((uint32_t)ThreadTid, SchedulingPolicy,
                                     SchedulingParameters.sched_priority, ThreadCPU);

    memset(DatagramList, 0, sizeof(DatagramList));
    memset(SourceAddresses, 0, sizeof(SourceAddresses));
    memset(QueueArrivalNs, 0, sizeof(QueueArrivalNs));
    for (MsgIndex = 0; MsgIndex < VSPKMAXRECVBATCHFRAMES; MsgIndex++)
    {
        IovecList[MsgIndex].iov_base = UDPInBuffers[MsgIndex];
        IovecList[MsgIndex].iov_len = VSPEAKERAUDIOSIZE;
        DatagramList[MsgIndex].msg_hdr.msg_iov = &IovecList[MsgIndex];
        DatagramList[MsgIndex].msg_hdr.msg_iovlen = 1;
        DatagramList[MsgIndex].msg_hdr.msg_name = &SourceAddresses[MsgIndex];
        DatagramList[MsgIndex].msg_hdr.msg_namelen = sizeof(SourceAddresses[MsgIndex]);
    }

    //
    // setup DMA buffer
    //
    if (posix_memalign((void**)&SpkWriteBuffer, VALIGNMENT, SpkBufferSize) != 0)
    {
        SpkWriteBuffer = NULL;
        printf("spkr write buffer allocation failed\n");
        atomic_store(&ThreadError, true);
        goto cleanup;
    }
    SpkBasePtr = SpkWriteBuffer + VBASE;
    memset(SpkWriteBuffer, 0, SpkBufferSize);

    //
    // open DMA device driver
    // opened write only to accommodate potential use of a different XDMA device driver
    //
    DMAWritefile_fd = open(VSPKDMADEVICE, O_WRONLY);
    if (DMAWritefile_fd < 0)
    {
        perror("XDMA write device open failed for spk data");
        atomic_store(&ThreadError, true);
        goto cleanup;
    }
    ResetDMAStreamFIFO(eSpkCodecDMA);
    SetupFIFOMonitorChannel(eSpkCodecDMA, false);

  //
  // main processing loop
  // modified to have the same structure as outgoing threads; capable of being stopped and started.
  //
    while(!atomic_load(&ExitRequested))
    {
        LoopStartNs = GetMonotonicTimeNs();
        LoopGapNs = 0;
        if((PreviousLoopStartNs != 0U) && PrevSDRActive && (LoopStartNs >= PreviousLoopStartNs))
        {
            LoopGapNs = LoopStartNs - PreviousLoopStartNs;
            P23PerfTelemetryObserveSpeakerLoopGap(LoopGapNs);
        }
        PreviousLoopStartNs = LoopStartNs;
        ThreadCPU = sched_getcpu();
        P23PerfTelemetrySetSpeakerThreadCPU(ThreadCPU);
        UnderflowEventMonotonicNs = 0;

        if(atomic_load(&ThreadData->Cmdid) & VBITCHANGEPORT)
        {
            printf("Speaker audio request change port\n");
            close(GetThreadSocketFD(ThreadData));
            if(MakeSocket(ThreadData, 0) != 0)
            {
                perror("MakeSocket, Speaker audio");
                atomic_store(&ThreadError, true);
                break;
            }
            atomic_fetch_and(&ThreadData->Cmdid, ~((uint_fast32_t)VBITCHANGEPORT));
        }

        //
        // now released to start processing. Setup buffers.
        //
        bool SDRActiveNow = atomic_load(&SDRActive);
        if(SDRActiveNow && !PrevSDRActive)                  // detect SDRActive has been asserted
        {
            StartupCount = VSTARTUPDELAY;
            StartupGraceCount = VSTARTUPGRACEFRAMES;
            ImmediateRefill = true;
            UnderflowActive = false;
            PrefillActive = true;
            QueueHead = 0;
            QueueCount = 0;
            LastObservedFIFOFrames = 0;
            LastPacketNs = 0;
            LastReceiveDurationNs = 0;
            LastDMAWriteDurationNs = 0;
            GapMuteActive = false;
            P2SequenceReset(&SequenceTracker);
            memset(QueueArrivalNs, 0, sizeof(QueueArrivalNs));
        }
        else if(!SDRActiveNow)
        {
            UnderflowActive = false;
            PrefillActive = true;
            Current = 0;
            QueueHead = 0;
            QueueCount = 0;
            StartupGraceCount = 0;
            LastObservedFIFOFrames = 0;
            LastPacketNs = 0;
            GapMuteActive = false;
            P2SequenceReset(&SequenceTracker);
            memset(QueueArrivalNs, 0, sizeof(QueueArrivalNs));
        }
        PrevSDRActive = SDRActiveNow;

        if(QueueCount < VSPKSOFTQUEUEFRAMES)
        {
            unsigned int ReceiveGoal = VSPKSOFTQUEUEFRAMES - QueueCount;
            int SocketFD = atomic_load(&ThreadData->Socketid);
            if(ReceiveGoal > VSPKMAXRECVBATCHFRAMES)
                ReceiveGoal = VSPKMAXRECVBATCHFRAMES;

            LastReceiveDurationNs = 0;
            Received = 0;
            if(SDRActiveNow)
            {
                ReceiveStartNs = GetMonotonicTimeNs();
                uint64_t DeadlineNs = SpeakerReceiveDeadlineNs(ReceiveStartNs, QueueCount,
                    QueueArrivalNs[QueueHead], LastObservedFIFOFrames, StartupGraceCount);
                if(DeadlineNs > ReceiveStartNs)
                {
                    Received = ReceiveActiveSpeakerBatch(SocketFD, DatagramList, ReceiveGoal, DeadlineNs);
                    int ReceiveError = errno;
                    // Keep the existing telemetry field for total receive-stage time.
                    LastReceiveDurationNs = GetMonotonicElapsedNs(ReceiveStartNs);
                    P23PerfTelemetryObserveSpeakerReceiveDuration(LastReceiveDurationNs);
                    errno = ReceiveError;
                }
            }
            else
                Received = recvmmsg(SocketFD, DatagramList, ReceiveGoal, MSG_WAITFORONE, NULL);

            if((Received < 0) && (errno != EAGAIN) && (errno != EWOULDBLOCK) && (errno != EINTR))
            {
                perror("receive fail, Speaker data");
                P23PerfTelemetryCounterAdd(eP23PerfCounterSpkrRecvErrors, 1U);
                atomic_store(&ThreadError, true);
                break;
            }
            if(Received < 0)
                Received = 0;
        }
        else
        {
            Received = 0;
            LastReceiveDurationNs = 0;
        }

        if(Received > 0)                                        // we have received one or more packets
        {
            for(MsgIndex = 0; MsgIndex < (unsigned int)Received; MsgIndex++)
            {
                uint32_t QueueTail = 0;
                uint32_t PacketSequence = 0;
                uint32_t MissingFrames = 0;
                uint32_t InsertedFrames = 0;
                uint32_t SilenceFrames = 0;
                uint32_t FreeFrames = 0;
                uint64_t PacketArrivalNs = 0;

                if(DatagramList[MsgIndex].msg_len != VSPEAKERAUDIOSIZE)
                    continue;
                if((DatagramList[MsgIndex].msg_hdr.msg_flags & MSG_TRUNC) != 0)
                    continue;
                uint64_t PacketEpoch = 0;
                if(!ControllerLeaseMatchesEpoch(&SourceAddresses[MsgIndex], &PacketEpoch))
                    continue;
                if(PacketEpoch != StreamEpoch)
                {
                    QueueHead = QueueCount = 0;
                    memset(QueueArrivalNs, 0, sizeof(QueueArrivalNs));
                    StartupCount = VSTARTUPDELAY;
                    StartupGraceCount = VSTARTUPGRACEFRAMES;
                    ImmediateRefill = true;
                    UnderflowActive = false;
                    PrefillActive = true;
                    LastObservedFIFOFrames = 0;
                    LastPacketNs = 0;
                    GapMuteActive = false;
                    P2SequenceReset(&SequenceTracker);
                    StreamEpoch = PacketEpoch;
                    StreamSource = SourceAddresses[MsgIndex];
                }
                if(QueueCount >= VSPKSOFTQUEUEFRAMES)
                    break;
                PacketSequence = rd_be_u32(UDPInBuffers[MsgIndex]);
                if(!P2SequenceAccept(&SequenceTracker, PacketSequence, &MissingFrames))
                    continue;
                if(StartupCount != 0)                                   // decrement startup message count
                    StartupCount--;
                if(StartupGraceCount != 0U)
                    StartupGraceCount--;
                atomic_store(&NewMessageReceived, true);
                P23PerfTelemetryCounterAdd(eP23PerfCounterSpkrPackets, 1U);
                P23PerfTelemetryCounterAdd(eP23PerfCounterSpkrBytes, VSPEAKERAUDIOSIZE);
                PacketArrivalNs = GetMonotonicTimeNs();
                if(MissingFrames != 0U)
                {
                    P23PerfTelemetryCounterAdd(eP23PerfCounterSpkrGapEvents, 1U);
                    PrefillActive = true;

                    FreeFrames = VSPKSOFTQUEUEFRAMES - QueueCount;
                    if(FreeFrames > 0U)
                        FreeFrames--;
                    SilenceFrames = (MissingFrames < FreeFrames) ? MissingFrames : FreeFrames;
                    if(SilenceFrames > VSPKMAXSEQUENCEGAPSILENCE)
                        SilenceFrames = VSPKMAXSEQUENCEGAPSILENCE;
                    while(SilenceFrames != 0U)
                    {
                        QueueTail = (QueueHead + QueueCount) % VSPKSOFTQUEUEFRAMES;
                        memset(QueueBuffers[QueueTail], 0, VDMATRANSFERSIZE);
                        QueueArrivalNs[QueueTail] = PacketArrivalNs;
                        QueueCount++;
                        SilenceFrames--;
                        InsertedFrames++;
                    }
                    if(InsertedFrames != 0U)
                        P23PerfTelemetryCounterAdd(eP23PerfCounterSpkrSilenceFrames, InsertedFrames);
                    if(MissingFrames > InsertedFrames)
                        P23PerfTelemetryCounterAdd(eP23PerfCounterSpkrGapDroppedFrames, (uint64_t)(MissingFrames - InsertedFrames));
                }
                QueueTail = (QueueHead + QueueCount) % VSPKSOFTQUEUEFRAMES;
                memcpy(QueueBuffers[QueueTail], UDPInBuffers[MsgIndex] + 4, VDMATRANSFERSIZE);     // store speaker samples in the software reserve
                QueueArrivalNs[QueueTail] = PacketArrivalNs;
                LastPacketNs = PacketArrivalNs;
                QueueCount++;
                GapMuteActive = false;
            }
        }
        else if(SDRActiveNow && (LastPacketNs != 0) && (QueueCount == 0U))
        {
            NowNs = GetMonotonicTimeNs();
            if(((NowNs - LastPacketNs) / 1000ULL) >= VSPKSTALLDETECTUS)
            {
                if(!GapMuteActive)
                    P23PerfTelemetryCounterAdd(eP23PerfCounterSpkrStallEvents, 1U);
                PrefillActive = true;
                GapMuteActive = true;
                ImmediateRefill = true;
            }
        }
        P23PerfTelemetryObserveSpeakerQueueDepth(QueueCount);

        if(QueueCount == 0)
        {
            if(!GapMuteActive)
                continue;

            Depth = ReadFIFOMonitorChannel(eSpkCodecDMA, &FIFOOverflow, &FIFOOverThreshold, &FIFOUnderflow, &Current);
            LastObservedFIFOFrames = Current / VMEMWORDSPERFRAME;
            if((StartupCount == 0) && FIFOOverThreshold && UseDebug)
                printf("Codec speaker FIFO Overthreshold, depth now = %d\n", Current);
            if(FIFOUnderflow)
                PrefillActive = true;
            NewUnderflowEventMonotonicNs = NoteSpeakerUnderflow(
                (StartupCount == 0) && SDRActiveNow, FIFOUnderflow, &UnderflowActive,
                Current, QueueCount, 0, PrefillActive, GapMuteActive, LoopGapNs,
                LastReceiveDurationNs, LastDMAWriteDurationNs);
            if(NewUnderflowEventMonotonicNs != 0U)
                UnderflowEventMonotonicNs = NewUnderflowEventMonotonicNs;

            SilenceFramesToWrite = GetSpeakerGapSilenceFrames(Current, Depth / VMEMWORDSPERFRAME);
            if(UnderflowEventMonotonicNs != 0U)
                P23PerfTelemetrySetSpeakerUnderrunRefill(UnderflowEventMonotonicNs,
                                                         SilenceFramesToWrite, 0U);
            if(SilenceFramesToWrite == 0)
                continue;

            if(!SpeakerOwnerCurrent(&StreamSource, StreamEpoch))
            {
                PrevSDRActive = false;
                continue;
            }
            WriteBytes = SilenceFramesToWrite * VDMATRANSFERSIZE;
            memset(SpkBasePtr, 0, WriteBytes);
            DMAWriteStartNs = GetMonotonicTimeNs();
            if(DMAWriteToFPGA(DMAWritefile_fd, SpkBasePtr, WriteBytes, VADDRSPKRSTREAMWRITE) < 0)
            {
                LastDMAWriteDurationNs = GetMonotonicElapsedNs(DMAWriteStartNs);
                P23PerfTelemetryObserveSpeakerDMAWriteDuration(LastDMAWriteDurationNs);
                P23PerfTelemetryCounterAdd(eP23PerfCounterSpkrDMAErrors, 1U);
                atomic_store(&ThreadError, true);
                break;
            }
            LastDMAWriteDurationNs = GetMonotonicElapsedNs(DMAWriteStartNs);
            P23PerfTelemetryObserveSpeakerDMAWriteDuration(LastDMAWriteDurationNs);
            if(UnderflowEventMonotonicNs != 0U)
                P23PerfTelemetrySetSpeakerUnderrunRefill(UnderflowEventMonotonicNs,
                                                         SilenceFramesToWrite,
                                                         SilenceFramesToWrite);
            P23PerfTelemetryCounterAdd(eP23PerfCounterSpkrDMAWrites, 1U);
            P23PerfTelemetryCounterAdd(eP23PerfCounterSpkrDMAWriteBytes, WriteBytes);
            P23PerfTelemetryCounterAdd(eP23PerfCounterSpkrSilenceFrames, SilenceFramesToWrite);
            continue;
        }

        QueueAgeUs = 0;
        if(QueueArrivalNs[QueueHead] != 0)
            QueueAgeUs = (GetMonotonicTimeNs() - QueueArrivalNs[QueueHead]) / 1000ULL;

        Depth = ReadFIFOMonitorChannel(eSpkCodecDMA, &FIFOOverflow, &FIFOOverThreshold, &FIFOUnderflow, &Current);        // refresh actual FIFO occupancy before deciding to keep batching
        LastObservedFIFOFrames = Current / VMEMWORDSPERFRAME;
        if((StartupCount == 0) && FIFOOverThreshold && UseDebug)
            printf("Codec speaker FIFO Overthreshold, depth now = %d\n", Current);
        if(FIFOUnderflow)
            PrefillActive = true;
        NewUnderflowEventMonotonicNs = NoteSpeakerUnderflow(
            (StartupCount == 0) && SDRActiveNow, FIFOUnderflow, &UnderflowActive,
            Current, QueueCount, QueueAgeUs, PrefillActive, GapMuteActive, LoopGapNs,
            LastReceiveDurationNs, LastDMAWriteDurationNs);
        if(NewUnderflowEventMonotonicNs != 0U)
            UnderflowEventMonotonicNs = NewUnderflowEventMonotonicNs;

        FramesToWrite = GetSpeakerWriteFrames(Current, &PrefillActive, QueueCount, QueueAgeUs, &ImmediateRefill);
        if(FramesToWrite == 0)
            continue;

        while (((Depth / VMEMWORDSPERFRAME) == 0U) && !atomic_load(&ExitRequested))
        {
            usleep(500);
            if(!SpeakerOwnerCurrent(&StreamSource, StreamEpoch))
                break;
            Depth = ReadFIFOMonitorChannel(eSpkCodecDMA, &FIFOOverflow, &FIFOOverThreshold, &FIFOUnderflow, &Current);
            LastObservedFIFOFrames = Current / VMEMWORDSPERFRAME;
            if((StartupCount == 0) && FIFOOverThreshold && UseDebug)
                printf("Codec speaker FIFO Overthreshold, depth now = %d\n", Current);
            if(FIFOUnderflow)
                PrefillActive = true;
            NewUnderflowEventMonotonicNs = NoteSpeakerUnderflow(
                (StartupCount == 0) && SDRActiveNow, FIFOUnderflow, &UnderflowActive,
                Current, QueueCount, QueueAgeUs, PrefillActive, GapMuteActive, LoopGapNs,
                LastReceiveDurationNs, LastDMAWriteDurationNs);
            if(NewUnderflowEventMonotonicNs != 0U)
                UnderflowEventMonotonicNs = NewUnderflowEventMonotonicNs;
        }
        if(atomic_load(&ExitRequested))
            break;

        // A timeout can return without a new packet to reveal a lease change.
        if(!SpeakerOwnerCurrent(&StreamSource, StreamEpoch))
        {
            PrevSDRActive = false;  // reset the queue on the next iteration
            continue;
        }
        if(FramesToWrite > (Depth / VMEMWORDSPERFRAME))
            FramesToWrite = Depth / VMEMWORDSPERFRAME;
        if(UnderflowEventMonotonicNs != 0U)
            P23PerfTelemetrySetSpeakerUnderrunRefill(UnderflowEventMonotonicNs,
                                                     FramesToWrite, 0U);
        if(FramesToWrite == 0)
            continue;

        for(FrameIndex = 0; FrameIndex < FramesToWrite; FrameIndex++)
        {
            memcpy(SpkBasePtr + (FrameIndex * VDMATRANSFERSIZE), QueueBuffers[QueueHead], VDMATRANSFERSIZE);
            QueueArrivalNs[QueueHead] = 0;
            QueueHead = (QueueHead + 1U) % VSPKSOFTQUEUEFRAMES;
            QueueCount--;
        }

        WriteBytes = FramesToWrite * VDMATRANSFERSIZE;
        DMAWriteStartNs = GetMonotonicTimeNs();
        if(DMAWriteToFPGA(DMAWritefile_fd, SpkBasePtr, WriteBytes, VADDRSPKRSTREAMWRITE) < 0)
        {
            LastDMAWriteDurationNs = GetMonotonicElapsedNs(DMAWriteStartNs);
            P23PerfTelemetryObserveSpeakerDMAWriteDuration(LastDMAWriteDurationNs);
            P23PerfTelemetryCounterAdd(eP23PerfCounterSpkrDMAErrors, 1U);
            atomic_store(&ThreadError, true);
            break;
        }
        LastDMAWriteDurationNs = GetMonotonicElapsedNs(DMAWriteStartNs);
        P23PerfTelemetryObserveSpeakerDMAWriteDuration(LastDMAWriteDurationNs);
        if(UnderflowEventMonotonicNs != 0U)
            P23PerfTelemetrySetSpeakerUnderrunRefill(UnderflowEventMonotonicNs,
                                                     FramesToWrite, FramesToWrite);
        P23PerfTelemetryCounterAdd(eP23PerfCounterSpkrDMAWrites, 1U);
        P23PerfTelemetryCounterAdd(eP23PerfCounterSpkrDMAWriteBytes, WriteBytes);
        Current += FramesToWrite * VMEMWORDSPERFRAME;
        LastObservedFIFOFrames = Current / VMEMWORDSPERFRAME;
        if(Current >= (VSPKPREFILLHIGHFRAMES * VMEMWORDSPERFRAME))
            PrefillActive = false;
    }
//
// close down thread
//
cleanup:
    if(DMAWritefile_fd >= 0)
        close(DMAWritefile_fd);
    free(SpkWriteBuffer);
    if(atomic_load(&ThreadData->Socketid) > 0)
        close(atomic_load(&ThreadData->Socketid));    // close incoming data socket
    atomic_store(&ThreadData->Socketid, 0);
    atomic_store(&ThreadData->Active, false);     // indicate it is closed
    return NULL;
}
