/* No device access. Exercise the production speaker decisions. */
#include "../InSpkrAudio.c"
#include <assert.h>

static void TestRefill(void)
{
    bool Prefill = false, Immediate = true;
    assert(GetSpeakerWriteFrames(0, &Prefill, 0, 10000, &Immediate, VSPKEMERGENCYLOWFRAMES) == 0);
    assert(GetSpeakerWriteFrames(0, &Prefill, 1, 0, &Immediate, VSPKEMERGENCYLOWFRAMES) == 1);
    assert(!Immediate);
    assert(GetSpeakerWriteFrames(0, &Prefill, 1, 686, &Immediate, VSPKEMERGENCYLOWFRAMES) == 0);
    assert(GetSpeakerWriteFrames(0, &Prefill, 1, 750, &Immediate, VSPKEMERGENCYLOWFRAMES) == 1);
    assert(GetSpeakerWriteFrames(127, &Prefill, 1, 500, &Immediate, VSPKEMERGENCYLOWFRAMES) == 0);
    assert(!Immediate);
    assert(GetSpeakerWriteFrames(128, &Prefill, 1, 500, &Immediate, VSPKEMERGENCYLOWFRAMES) == 0);
    assert(Immediate);
    assert(GetSpeakerWriteFrames(0, &Prefill, 1, 686, &Immediate, VSPKEMERGENCYLOWFRAMES) == 1);
    assert(GetSpeakerWriteFrames(0, &Prefill, 2, 0, &Immediate, VSPKEMERGENCYLOWFRAMES) == 2);
    assert(GetSpeakerWriteFrames(0, &Prefill, 32, 0, &Immediate, VSPKEMERGENCYLOWFRAMES) == VSPKMAXDMAWRITEFRAMES);
    assert(Prefill);
    /* The earlier refill has been consumed. Preserve the age cap. */
    for(unsigned int Words = 1; Words < VSPKEMERGENCYLOWFRAMES * VMEMWORDSPERFRAME; ++Words)
    {
        assert(GetSpeakerWriteFrames(Words, &Prefill, 1, 749, &Immediate, VSPKEMERGENCYLOWFRAMES) == 0);
        assert(GetSpeakerWriteFrames(Words, &Prefill, 1, 750, &Immediate, VSPKEMERGENCYLOWFRAMES) == 1);
        assert(GetSpeakerWriteFrames(Words, &Prefill, 2, 0, &Immediate, VSPKEMERGENCYLOWFRAMES) == 2);
    }
    assert(GetSpeakerWriteFrames(160, &Prefill, 1, 2999, &Immediate, VSPKEMERGENCYLOWFRAMES) == 0);
    assert(GetSpeakerWriteFrames(160, &Prefill, 1, 3000, &Immediate, VSPKEMERGENCYLOWFRAMES) == 1);
    assert(GetSpeakerWriteFrames(512, &Prefill, 3, 0, &Immediate, VSPKEMERGENCYLOWFRAMES) == 3);
    assert(!Prefill);
    assert(GetSpeakerWriteFrames(512, &Prefill, 2, 2999, &Immediate, VSPKEMERGENCYLOWFRAMES) == 0);
    assert(GetSpeakerGapSilenceFrames(0, 0) == 0);
    assert(GetSpeakerGapSilenceFrames(0, 12) == VSPKGAPSILENCEMAXWRITEFRAMES);
    puts("speaker empty FIFO, 686 us incident, reserve, age and size limits passed");
}

static void TestDeadlines(void)
{
    uint64_t Now = 1000000000ULL;
    assert(SpeakerReceiveDeadlineNs(Now, 0, 0, 0, 200, VSPKEMERGENCYLOWFRAMES) == Now + 1000000);
    assert(SpeakerReceiveDeadlineNs(Now, 1, Now, 8, 0, VSPKEMERGENCYLOWFRAMES) == Now + 500000);
    assert(SpeakerReceiveDeadlineNs(Now, 1, Now - 2950000, 8, 0, VSPKEMERGENCYLOWFRAMES) == Now + 50000);
    assert(SpeakerReceiveDeadlineNs(Now, 1, Now - 3000000, 8, 0, VSPKEMERGENCYLOWFRAMES) == Now);
    assert(SpeakerReceiveDeadlineNs(Now, 1, Now, 3, 0, VSPKEMERGENCYLOWFRAMES) == Now + 250000);
    assert(SpeakerReceiveDeadlineNs(Now, 1, Now - 686000, 0, 0, VSPKEMERGENCYLOWFRAMES) == Now + 64000);
    assert(SpeakerReceiveDeadlineNs(Now, 2, Now, 0, 0, VSPKEMERGENCYLOWFRAMES) == Now);
    assert(SpeakerReceiveDeadlineNs(Now, 1, Now, 8, 1, VSPKEMERGENCYLOWFRAMES) == Now + 250000);
}

static void TestPrediction(void)
{
    for (unsigned int Words = 0; Words <= 32; ++Words)
    {
        bool Prefill = false, Immediate = true;
        uint32_t Write = GetSpeakerWriteFrames(Words, &Prefill, 1, 0, &Immediate, 4);
        assert(Write == (Words <= 12));
        assert(GetSpeakerWriteFrames(Words, &Prefill, 1, 0, &Immediate, 4) == 0);
        assert(GetSpeakerWriteFrames(Words, &Prefill, 1, 750, &Immediate, 4) == 1);
    }
    bool Prefill = true, Immediate = true;
    assert(GetSpeakerWriteFrames(4, &Prefill, 1, 0, &Immediate, 8) == 1 && !Immediate);
    assert(GetSpeakerWriteFrames(127, &Prefill, 1, 0, &Immediate, 8) == 0 && !Immediate);
    assert(GetSpeakerWriteFrames(128, &Prefill, 0, 0, &Immediate, 8) == 0 && Immediate);
    assert(GetSpeakerWriteFrames(12, &Prefill, 1, 0, &Immediate, 8) == 1);
    puts("speaker 500 us prediction, single use and re-arm passed");
}

static void TestAdaptive(void)
{
    TSpeakerReserve R = ResetSpeakerReserve(true);
    uint64_t T = 1000000000ULL;
    ObserveSpeakerDelivery(&R, 0, T);
    ObserveSpeakerDelivery(&R, T, T + 4000000);
    assert(R.LowFrames == 4);
    ObserveSpeakerDelivery(&R, T, T + 4000001);
    assert(R.LowFrames == 5);
    ObserveSpeakerDelivery(&R, T, T + 19000000);
    assert(R.LowFrames == 8);
    bool Pre = false, Armed = true;
    assert(GetSpeakerWriteFrames(192, &Pre, 2, 1, &Armed, 4) == 0);
    assert(GetSpeakerWriteFrames(192, &Pre, 2, 1, &Armed, R.LowFrames) == 2);
    assert(SpeakerReceiveDeadlineNs(T, 2, T, 6, 0, R.LowFrames) == T);
    assert(SpeakerReceiveDeadlineNs(T, 1, T, 6, 0, R.LowFrames) == T + 500000);
    assert(SpeakerReceiveDeadlineNs(T, 1, T - 1700000, 6, 0, R.LowFrames) == T + 50000);
    assert(GetSpeakerWriteFrames(192, &Pre, 1, 1749, &Armed, R.LowFrames) == 0);
    assert(GetSpeakerWriteFrames(192, &Pre, 1, 1750, &Armed, R.LowFrames) == 1);
    for (uint32_t N = 8; N > 4; N--)
    {
        uint64_t Decay = R.DecayNs;
        ObserveSpeakerDelivery(&R, Decay - 1000001, Decay - 1);
        assert(R.LowFrames == N);
        ObserveSpeakerDelivery(&R, Decay - 1000000, Decay);
        assert(R.LowFrames == N - 1);
    }
    ObserveSpeakerDelivery(&R, T, T + 8000000);
    assert(R.LowFrames == 7);
    ObserveSpeakerDelivery(&R, T, T + 20000000);
    assert(R.LowFrames == 4 && !R.DecayNs);
    R = ResetSpeakerReserve(false);
    ObserveSpeakerDelivery(&R, T, T + 8000000);
    assert(R.LowFrames == 4);
    puts("adaptive gap thresholds, cap, decay, disable, deadline and stall reset passed");
}

static void TestPlacementAndDepth(void)
{
    cpu_set_t Allowed;
    CPU_ZERO(&Allowed);
    CPU_SET(1, &Allowed);
    assert(SpeakerCPU("1", &Allowed) == 1);
    assert(SpeakerCPU("2", &Allowed) < 0);
    assert(SpeakerCPU("1x", &Allowed) < 0);
    assert(SpeakerCPU("-1", &Allowed) < 0);
    assert(SpeakerCPU("999999999999999999999", &Allowed) < 0);
    assert(SpeakerCPU(NULL, &Allowed) < 0);
    PublishSpeakerDepth(12, 1000000000ULL);
    uint64_t End = atomic_load(&SpeakerDrainNs);
    assert(RemainingSpeakerSamples(End, 1000000000ULL) == 24);
    assert(RemainingSpeakerSamples(End, 1000250000ULL) == 12);
    assert(RemainingSpeakerSamples(End, 1000500000ULL) == 0);
    assert(RemainingSpeakerSamples(End, 1000510000ULL) == 0);
    PublishSpeakerDepth(1024, GetMonotonicTimeNs());
    assert(P2SpeakerDepthSamples() <= 2048);
    PublishSpeakerDepth(0, 0);
    assert(!P2SpeakerDepthSamples());
    puts("speaker CPU selection and depth bounds passed");
}

static void TestBatch(void)
{
    int Pair[2];
    struct mmsghdr Messages[3] = {0};
    struct iovec Vectors[3];
    char Bytes[3] = {0};
    for(unsigned int I = 0; I < 3; ++I)
    {
        Vectors[I] = (struct iovec){.iov_base = &Bytes[I], .iov_len = 1};
        Messages[I].msg_hdr.msg_iov = &Vectors[I];
        Messages[I].msg_hdr.msg_iovlen = 1;
    }
    assert(socketpair(AF_UNIX, SOCK_DGRAM, 0, Pair) == 0);
    uint64_t Start = GetMonotonicTimeNs();
    assert(ReceiveActiveSpeakerBatch(Pair[0], Messages, 3, Start + 500000) == 0);
    assert(send(Pair[1], "a", 1, 0) == 1);
    assert(send(Pair[1], "b", 1, 0) == 1);
    assert(send(Pair[1], "c", 1, 0) == 1);
    /* Expired budget must leave pending data untouched. */
    assert(ReceiveActiveSpeakerBatch(Pair[0], Messages, 3, Start) == 0);
    assert(ReceiveActiveSpeakerBatch(Pair[0], Messages, 2, GetMonotonicTimeNs() + 100000000) == 2);
    assert(Bytes[0] == 'a' && Bytes[1] == 'b');
    /* A short batch on a blocking descriptor must not wait for more. */
    assert(ReceiveActiveSpeakerBatch(Pair[0], Messages, 3, GetMonotonicTimeNs() + 100000000) == 1);
    assert(Bytes[0] == 'c');
    close(Pair[0]);
    assert(ReceiveActiveSpeakerBatch(Pair[0], Messages, 3, GetMonotonicTimeNs() + 100000000) == -1);
    assert(errno == EBADF);
    close(Pair[1]);
    puts("speaker receive deadlines, empty socket, expired wait, batch cap and short batch passed");
}

int main(void)
{
    TestRefill();
    TestDeadlines();
    TestPrediction();
    TestAdaptive();
    TestPlacementAndDepth();
    TestBatch();
    return 0;
}
