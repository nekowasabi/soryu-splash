#include "oracle.hpp"
#include <cassert>
#include <cmath>
#include <cstdio>
#include <random>
using namespace std;

static int test;

static long double exact(long double x, long double y, long double t) {
    switch (test) {
    case 1: return 1 + 0.6L*sin(2*x-y+t) + 0.4L*sin(x+2*y-t);
    case 2: return 1 + (1+t)*(1-x*x-y*y)*(1-x*x-y*y);
    case 3: return 1 + cos(3*t)*sin(x-2*y) + 0.5L*t*x*y;
    default: return 1 + sin(2*x-3*y+t) + t*(x*y+t);
    }
}

struct Field {
    double u,dt,dx,dy,xx,xy,yy,bilap;
};

static Field field(double x,double y,double t) {
    if (test==1) {
        double a=2*x-y+t,b=x+2*y-t;
        double s=0.6*sin(a),c=0.6*cos(a),v=0.4*sin(b),w=0.4*cos(b);
        return {1+s+v,c-w,2*c+w,-c+2*w,-4*s-v,2*s-2*v,-s-4*v,25*(s+v)};
    }
    if (test==2) {
        double a=1+t,d=x*x+y*y-1;
        return {1+a*d*d,d*d,4*a*x*d,4*a*y*d,4*a*(d+2*x*x),8*a*x*y,4*a*(d+2*y*y),64*a};
    }
    if (test==3) {
        double s=cos(3*t)*sin(x-2*y),c=cos(3*t)*cos(x-2*y);
        return {1+s+0.5*t*x*y,-3*sin(3*t)*sin(x-2*y)+0.5*x*y,
                c+0.5*t*y,-2*c+0.5*t*x,-s,2*s+0.5*t,-4*s,25*s};
    }
    double s=sin(2*x-3*y+t),c=cos(2*x-3*y+t);
    return {1+s+t*(x*y+t),c+x*y+2*t,2*c+t*y,-3*c+t*x,-4*s,6*s+t,-9*s,169*s};
}

void oracle_f(const double* p, int n, double* out) {
    for (; n--; p+=3) {
        auto z=field(p[0],p[1],p[2]);
        *out++ = z.dt+z.u*z.dx+z.xx+z.yy+z.bilap;
    }
}

void oracle_initial(const double* p, int n, double* out) {
    for (; n--; p+=2) *out++ = exact(p[0],p[1],0);
}

static void boundary(const double* p, int n, double* out, int order) {
    for (; n--; p+=3) {
        double r=hypot(p[0],p[1]), x=r?p[0]/r:1, y=r?p[1]/r:0;
        auto z=field(x,y,p[2]);
        if (!order) *out++ = z.u;
        else if (order==1) {
            *out++ = z.dx;
            *out++ = z.dy;
        } else {
            *out++ = z.xx;
            *out++ = z.xy;
            *out++ = z.xy;
            *out++ = z.yy;
        }
    }
}
void oracle_boundary(const double* p,int n,double* o) { boundary(p,n,o,0); }
void oracle_grad_u(const double* p,int n,double* o) { boundary(p,n,o,1); }
void oracle_hessian_u(const double* p,int n,double* o) { boundary(p,n,o,2); }

static void check(double* p) {
    double f,g[2],H[4],b,i;
    oracle_initial(p,1,&i);
    oracle_f(p,1,&f);
    oracle_grad_u(p,1,g);
    oracle_hessian_u(p,1,H);
    long double x=p[0], y=p[1], t=p[2], h=0.001L;
    assert(abs(i-exact(x,y,0))<1e-12);
    auto u=[&](int j,int k){return exact(x+j*h,y+k*h,t);};
    auto lap=[&](int j,int k){
        return (u(j+1,k)+u(j-1,k)+u(j,k+1)+u(j,k-1)-4*u(j,k))/(h*h);
    };
    auto dt=(exact(x,y,t+h)-exact(x,y,t-h))/(2*h);
    auto dx=(u(1,0)-u(-1,0))/(2*h);
    auto bilap=(lap(1,0)+lap(-1,0)+lap(0,1)+lap(0,-1)-4*lap(0,0))/(h*h);
    assert(abs(f-(dt+u(0,0)*dx+lap(0,0)+bilap))<0.0004);
    auto r=hypot(x,y);
    x/=r;
    y/=r;
    double q[]={double(x),double(y),double(t)};
    oracle_boundary(q,1,&b);
    assert(abs(b-u(0,0))<1e-12);
    assert(abs(g[0]-(u(1,0)-u(-1,0))/(2*h))<9e-6);
    assert(abs(g[1]-(u(0,1)-u(0,-1))/(2*h))<9e-6);
    assert(abs(H[0]-(u(1,0)+u(-1,0)-2*u(0,0))/(h*h))<7e-6);
    assert(abs(H[3]-(u(0,1)+u(0,-1)-2*u(0,0))/(h*h))<7e-6);
    assert(H[1]==H[2] && abs(H[1]-(u(1,1)-u(1,-1)-u(-1,1)+u(-1,-1))/(4*h*h))<14e-6);
}

#ifdef CONTROL
void u_hat(const double* p,int n,double* out) {
    for (; n--; p+=3) {
        double x=p[0],y=p[1],t=p[2],a=2*x-3*y;
        *out++ = test ? field(x,y,t).u : 1+t*t+x*y*t+sin(a)*cos(t)+cos(a)*sin(t);
    }
}
#else
#ifdef C_LINK
extern "C"
#endif
void u_hat(const double*,int,double*);
#endif

int main(int argc,char** argv) {
    assert(argc==2);
    test=argv[1][0]-'0';
    assert(test>=0 && test<=3);
    constexpr int n=4096;
    double p[3*n],out[n];
    mt19937 rng(40);
    auto uniform=[&](){return (rng()+0.5)/4294967296.;};
    for (int j=0;j<n;j++) {
        double r=sqrt(uniform()), a=2*acos(-1.)*uniform();
        p[3*j]=r*cos(a);
        p[3*j+1]=r*sin(a);
        p[3*j+2]=uniform();
#ifdef BOUNDARY_SAMPLES
        if (j < 256) {
            p[3*j] = cos(a);
            p[3*j+1] = sin(a);
        } else if (j < 512) p[3*j+2] = 0;
#endif
        out[j]=NAN;
        check(p+3*j);
    }
    u_hat(p,n,out);
    long double err=0,ref=0;
    for (int j=0;j<n;j++) {
        assert(isfinite(out[j]));
        auto v=exact(p[3*j],p[3*j+1],p[3*j+2]);
        err+=(out[j]-v)*(out[j]-v);
        ref+=v*v;
    }
    printf("n=%d SSE=%.12Lg reference_energy=%.12Lg relative_MSE=%.12Lg\n",n,err,ref,err/ref);
#ifdef CONTROL
    assert(err/ref<1e-28);
#endif
}
